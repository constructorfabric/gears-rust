//! Boundary tests for the text-field rules and the `trace_parent` format rule.
//!
//! Every text-field assertion is on the whole error value - field, rule and
//! detail - so a test says exactly what a caller would see rather than only
//! that something failed.

use crate::validate::{
    Envelope, EnvelopeError, Rule, TextFieldError, client_agent, description, is_trace_parent,
    source, subject,
};
use toolkit_gts::gts_id;

fn err(result: Result<(), TextFieldError>) -> TextFieldError {
    match result {
        Ok(()) => panic!("expected the value to be rejected"),
        Err(error) => error,
    }
}

// -- client_agent: printable ASCII, 1-256 bytes, RFC 9110 User-Agent ------

#[test]
fn client_agent_accepts_a_single_byte() {
    assert_eq!(client_agent("x"), Ok(()));
}

#[test]
fn client_agent_accepts_exactly_the_maximum() {
    assert_eq!(client_agent(&"x".repeat(256)), Ok(()));
}

#[test]
fn client_agent_rejects_one_byte_over_the_maximum() {
    let error = err(client_agent(&"x".repeat(257)));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Length);
    assert_eq!(error.detail(), "must be 1-256 bytes, got 257");
    assert_eq!(error.rule().as_reason(), "field_too_long");
}

#[test]
fn client_agent_rejects_empty() {
    let error = err(client_agent(""));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Length);
    assert_eq!(error.detail(), "must be 1-256 bytes, got 0");
}

#[test]
fn client_agent_rejects_an_embedded_control_byte() {
    let error = err(client_agent("agent\u{1}/1.0"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Encoding);
    assert_eq!(
        error.detail(),
        "must contain only printable ASCII (0x20-0x7E)"
    );
    assert_eq!(error.rule().as_reason(), "ascii_only");
}

#[test]
fn client_agent_rejects_del() {
    // 0x7F sits one past the printable range, and is exactly what
    // `str::is_ascii` admits - the looseness this rule replaces.
    let error = err(client_agent("agent\u{7f}"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Encoding);
    assert_eq!(
        error.detail(),
        "must contain only printable ASCII (0x20-0x7E)"
    );
}

#[test]
fn client_agent_rejects_a_multi_byte_character() {
    let error = err(client_agent("agent-\u{e9}"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Encoding);
    assert_eq!(
        error.detail(),
        "must contain only printable ASCII (0x20-0x7E)"
    );
}

#[test]
fn client_agent_reports_encoding_before_length() {
    // 200 two-byte characters: 200 characters, 400 bytes, so both rules are
    // broken. Encoding is reported because shortening the value would not
    // make it acceptable.
    //
    // This is also why the byte-versus-character distinction is not directly
    // observable: among values that satisfy the encoding rule, every byte is
    // one character, so the two counts cannot diverge. Measuring bytes is
    // what keeps the rule aligned with the schema's stated units, not a
    // behaviour a caller can provoke on its own.
    let error = err(client_agent(&"\u{e9}".repeat(200)));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Encoding);
}

#[test]
fn client_agent_accepts_a_realistic_agent_string() {
    assert_eq!(
        client_agent("cf-gears-event-broker-sdk/0.2.1 (linux)"),
        Ok(())
    );
}

#[test]
fn client_agent_rejects_an_empty_product_token() {
    let error = err(client_agent("/1.0"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_slash_without_a_version() {
    let error = err(client_agent("agent/"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_second_slash_in_one_product() {
    let error = err(client_agent("agent/1.0/2"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_trailing_space() {
    // RWS must be followed by a product or a comment.
    let error = err(client_agent("agent 1.0 "));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_leading_space() {
    let error = err(client_agent(" agent"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_an_unclosed_comment() {
    // Two spaces are one RWS; the comment never closes.
    let error = err(client_agent("agent  (x"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_closing_parenthesis_outside_a_comment() {
    let error = err(client_agent("agent x)"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_an_unbalanced_nested_comment() {
    let error = err(client_agent("agent (a (b)"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_an_at_sign_in_a_token() {
    let error = err(client_agent("agent@host"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_comment_as_the_first_element() {
    let error = err(client_agent("(comment)"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_comma_in_a_token() {
    let error = err(client_agent("agent,x"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_trailing_backslash_in_a_comment() {
    // A quoted-pair needs a byte after its backslash.
    let error = err(client_agent("agent (bad\\"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_double_quote_in_a_token() {
    let error = err(client_agent("a\"b"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_comment_without_a_space_before_it() {
    // Elements after the first are each preceded by RWS.
    let error = err(client_agent("agent(comment)"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_rejects_a_comment_closed_only_by_an_escaped_parenthesis() {
    // The quoted-pair takes the `)`, so the comment never closes.
    let error = err(client_agent("agent (bad\\)"));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Grammar);
    assert_eq!(
        error.detail(),
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )"
    );
    assert_eq!(error.rule().as_reason(), "user_agent_grammar");
}

#[test]
fn client_agent_accepts_a_product_with_a_version() {
    assert_eq!(client_agent("event-broker-sdk/0.1.0"), Ok(()));
}

#[test]
fn client_agent_accepts_a_browser_style_agent() {
    assert_eq!(
        client_agent("Mozilla/5.0 (X11; Linux x86_64) Gecko/20100101 Firefox/120.0"),
        Ok(())
    );
}

#[test]
fn client_agent_accepts_nested_comments() {
    assert_eq!(client_agent("agent (a (nested (deep)) comment)"), Ok(()));
}

#[test]
fn client_agent_accepts_an_escaped_parenthesis_in_a_comment() {
    assert_eq!(client_agent("agent (with \\) escaped)"), Ok(()));
}

#[test]
fn client_agent_accepts_several_products() {
    assert_eq!(client_agent("a/1 b/2 c"), Ok(()));
}

#[test]
fn client_agent_accepts_every_token_punctuation() {
    assert_eq!(client_agent("!#$%&'*+-.^_`|~"), Ok(()));
}

#[test]
fn client_agent_reports_length_before_grammar() {
    // 257 opening parentheses break both rules. Length is reported because
    // the grammar is judged only on a value of an admissible size.
    let error = err(client_agent(&"(".repeat(257)));
    assert_eq!(error.field(), "client_agent");
    assert_eq!(error.rule(), Rule::Length);
    assert_eq!(error.detail(), "must be 1-256 bytes, got 257");
}

// -- description: printable ASCII, 0-1024 bytes ---------------------------

#[test]
fn description_accepts_empty() {
    // Optional everywhere it appears, so "" and an absent field agree.
    assert_eq!(description(""), Ok(()));
}

#[test]
fn description_accepts_exactly_the_maximum() {
    assert_eq!(description(&"d".repeat(1024)), Ok(()));
}

#[test]
fn description_rejects_one_byte_over_the_maximum() {
    let error = err(description(&"d".repeat(1025)));
    assert_eq!(error.field(), "description");
    assert_eq!(error.rule(), Rule::Length);
    assert_eq!(error.detail(), "must be 0-1024 bytes, got 1025");
}

#[test]
fn description_rejects_a_multi_byte_character_and_a_control_byte() {
    // The pair scenario consumer/groups/1.06 sends.
    let error = err(description("caf\u{e9}\u{2} orders"));
    assert_eq!(error.field(), "description");
    assert_eq!(error.rule(), Rule::Encoding);
    assert_eq!(
        error.detail(),
        "must contain only printable ASCII (0x20-0x7E)"
    );
    assert_eq!(error.rule().as_reason(), "ascii_only");
}

// -- source: printable ASCII, 1-256 bytes ---------------------------------

#[test]
fn source_accepts_exactly_the_maximum() {
    assert_eq!(source(&"s".repeat(256)), Ok(()));
}

#[test]
fn source_rejects_one_byte_over_the_maximum() {
    let error = err(source(&"s".repeat(257)));
    assert_eq!(error.field(), "source");
    assert_eq!(error.rule(), Rule::Length);
    assert_eq!(error.detail(), "must be 1-256 bytes, got 257");
}

#[test]
fn source_rejects_empty() {
    let error = err(source(""));
    assert_eq!(error.field(), "source");
    assert_eq!(error.rule(), Rule::Length);
    assert_eq!(error.detail(), "must be 1-256 bytes, got 0");
}

#[test]
fn source_rejects_a_newline() {
    // A newline is a control byte, so a header-splitting value cannot pass.
    let error = err(source("orders\nservice"));
    assert_eq!(error.field(), "source");
    assert_eq!(error.rule(), Rule::Encoding);
}

// -- subject: printable ASCII, 1-1024 bytes -------------------------------

#[test]
fn subject_accepts_exactly_the_maximum() {
    assert_eq!(subject(&"j".repeat(1024)), Ok(()));
}

#[test]
fn subject_rejects_one_byte_over_the_maximum() {
    let error = err(subject(&"j".repeat(1025)));
    assert_eq!(error.field(), "subject");
    assert_eq!(error.rule(), Rule::Length);
    assert_eq!(error.detail(), "must be 1-1024 bytes, got 1025");
}

#[test]
fn subject_rejects_empty() {
    let error = err(subject(""));
    assert_eq!(error.field(), "subject");
    assert_eq!(error.rule(), Rule::Length);
    assert_eq!(error.detail(), "must be 1-1024 bytes, got 0");
}

#[test]
fn subject_bound_is_wider_than_source() {
    // The schemas differ deliberately - 1024 against 256 - so a value legal as
    // a subject can be illegal as a source. A shared function would have had
    // to pick one.
    let value = "j".repeat(512);
    assert_eq!(subject(&value), Ok(()));
    assert_eq!(err(source(&value)).rule(), Rule::Length);
}

// -- the schemas are the authority: bounds here must equal bounds there ----
//
// A `validate` function and the committed schema declaring the same field are
// two statements of one contract. These tests read the schema off disk and
// probe the validator at the boundaries it names, so a bound edited on one
// side and not the other fails here rather than in production.

fn committed_schema(file: &str) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../docs/schemas")
        .join(file);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("committed schema is valid JSON")
}

/// A field's declared contract, read from the schema rather than restated.
struct Declared {
    min: usize,
    max: usize,
    pattern: String,
}

fn declared(node: &serde_json::Value) -> Declared {
    let as_usize = |key: &str, fallback: usize| {
        node.get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(fallback)
    };
    Declared {
        min: as_usize("minLength", 0),
        max: as_usize("maxLength", 0),
        pattern: node
            .get("pattern")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

/// Probes a validator against a field's declared bounds: the maximum is
/// accepted, one byte past it is a `Length` rejection, and a byte below the
/// minimum is too when the minimum is above zero.
fn agrees_with(
    field: &Declared,
    validate: fn(&str) -> Result<(), TextFieldError>,
    expect_empty_ok: bool,
) {
    assert!(field.max > 0, "schema declares no maxLength");
    assert_eq!(validate(&"x".repeat(field.max)), Ok(()));
    assert_eq!(
        err(validate(&"x".repeat(field.max + 1))).rule(),
        Rule::Length
    );
    if expect_empty_ok {
        assert_eq!(
            field.min, 0,
            "schema minLength disagrees: empty is accepted"
        );
        assert_eq!(validate(""), Ok(()));
    } else {
        assert_eq!(
            field.min, 1,
            "schema minLength disagrees: empty is rejected"
        );
        assert_eq!(err(validate("")).rule(), Rule::Length);
    }
    // Both printable-ASCII spellings differ only in whether they admit empty.
    let expected = if expect_empty_ok {
        r"^[\x20-\x7E]*$"
    } else {
        r"^[\x20-\x7E]+$"
    };
    assert_eq!(field.pattern, expected);
}

#[test]
fn client_agent_agrees_with_the_consumer_group_schema() {
    let schema = committed_schema("gts.cf.core.events.consumer_group.v1~.schema.json");
    let node = &schema["definitions"]["CreateRequest"]["properties"]["client_agent"];
    agrees_with(&declared(node), client_agent, false);
}

#[test]
fn client_agent_agrees_with_the_subscription_schema() {
    // The same field on another resource - the bound must not have drifted
    // between the two schemas that declare it.
    let schema = committed_schema("gts.cf.core.events.subscription.v1~.schema.json");
    let node = &schema["properties"]["client_agent"];
    agrees_with(&declared(node), client_agent, false);
}

#[test]
fn description_agrees_with_the_consumer_group_schema() {
    let schema = committed_schema("gts.cf.core.events.consumer_group.v1~.schema.json");
    let node = &schema["definitions"]["CreateRequest"]["properties"]["description"];
    agrees_with(&declared(node), description, true);
}

#[test]
fn description_agrees_with_the_topic_schema() {
    let schema = committed_schema("gts.cf.core.events.topic.v1~.schema.json");
    let node = &schema["properties"]["description"];
    agrees_with(&declared(node), description, true);
}

#[test]
fn source_agrees_with_the_event_schema() {
    let schema = committed_schema("gts.cf.core.events.event.v1~.schema.json");
    let node = &schema["properties"]["source"];
    // `source` declares no `minLength`, but its `+` pattern rejects empty, so
    // the validator's 1-byte floor is what the schema means rather than what
    // it spells.
    let field = declared(node);
    assert_eq!(field.max, 256);
    assert_eq!(field.pattern, r"^[\x20-\x7E]+$");
    assert_eq!(source(&"x".repeat(256)), Ok(()));
    assert_eq!(err(source(&"x".repeat(257))).rule(), Rule::Length);
    assert_eq!(err(source("")).rule(), Rule::Length);
}

#[test]
fn subject_agrees_with_the_event_schema() {
    let schema = committed_schema("gts.cf.core.events.event.v1~.schema.json");
    let node = &schema["properties"]["subject"];
    agrees_with(&declared(node), subject, false);
}

// -- trace_parent: the base event schema's W3C traceparent pattern --------

#[test]
fn a_trace_parent_must_match_the_w3c_pattern() {
    assert!(is_trace_parent(
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
    ));
    // Each value breaks exactly one rule: uppercase hex, a short group, a fifth group.
    assert!(!is_trace_parent(
        "00-0AF7651916CD43DD8448EB211C80319C-B7AD6B7169203331-01"
    ));
    assert!(!is_trace_parent("00-0af7-b7ad6b7169203331-01"));
    assert!(!is_trace_parent(
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01-ff"
    ));
}

// -- Envelope: one validator for the envelope values every publish path shares --

use gts::{GtsIdPattern, GtsTypeId};
use uuid::Uuid;

const ENVELOPE_TENANT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);
const ENVELOPE_SUBJECT_TYPE: &str = gts_id!("gts.acme.crm.accounts.tenant.v1~");
const ENVELOPE_TRACE: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
const ENVELOPE_EVENT_TYPE: &str = gts_id!("gts.acme.crm.orders.order_placed.v1~");

/// A plumbing fixture: an envelope whose every member is valid, with `member` overridden.
fn valid_envelope(override_member: impl FnOnce(&mut Envelope<'static>)) -> Envelope<'static> {
    let mut envelope = Envelope {
        subject_tenant: ENVELOPE_TENANT,
        source: Some("orders-service"),
        subject: "order-1",
        subject_type: ENVELOPE_SUBJECT_TYPE,
        subject_owner: None,
        trace_parent: Some(ENVELOPE_TRACE),
    };
    override_member(&mut envelope);
    envelope
}

fn text_error(error: &EnvelopeError) -> (&'static str, Rule, &str) {
    let EnvelopeError::Text(text) = error else {
        panic!("expected a text-field error, got {error:?}");
    };
    (text.field(), text.rule(), text.detail())
}

#[test]
fn an_envelope_with_every_member_valid_checks_to_its_parsed_subject_type() {
    let envelope = valid_envelope(|_| ());
    assert_eq!(envelope.check(), Ok(GtsTypeId::new(ENVELOPE_SUBJECT_TYPE)));
}

#[test]
fn an_envelope_refuses_the_nil_tenant_before_its_other_members() {
    let error = valid_envelope(|envelope| envelope.subject_tenant = Uuid::nil())
        .check()
        .unwrap_err();
    assert_eq!(error, EnvelopeError::InvalidTenant);
}

#[test]
fn an_envelope_refuses_a_source_that_breaks_its_text_rule() {
    let error = valid_envelope(|envelope| envelope.source = Some("PLANTED-\u{e9}"))
        .check()
        .unwrap_err();
    assert_eq!(
        text_error(&error),
        (
            "source",
            Rule::Encoding,
            "must contain only printable ASCII (0x20-0x7E)"
        )
    );
}

#[test]
fn an_envelope_refuses_a_subject_that_breaks_its_text_rule() {
    let error = valid_envelope(|envelope| envelope.subject = "")
        .check()
        .unwrap_err();
    assert_eq!(
        text_error(&error),
        ("subject", Rule::Length, "must be 1-1024 bytes, got 0")
    );
}

#[test]
fn an_envelope_refuses_a_subject_type_that_is_not_a_gts_type_id() {
    let error = valid_envelope(|envelope| envelope.subject_type = "abc")
        .check()
        .unwrap_err();
    assert_eq!(
        error,
        EnvelopeError::InvalidSubjectType {
            detail: "must be a valid GTS id".to_owned()
        }
    );
}

#[test]
fn an_envelope_refuses_a_subject_type_that_is_an_instance_id() {
    let error = valid_envelope(|envelope| {
        envelope.subject_type = "gts.acme.crm.accounts.tenant.v1~a.b.c.d.v1.0"
    })
    .check()
    .unwrap_err();
    assert_eq!(
        error,
        EnvelopeError::InvalidSubjectType {
            detail: "must be a GTS type id (trailing '~') - subject_type names a kind of \
                     entity, not one instance of it"
                .to_owned()
        }
    );
}

#[test]
fn an_envelope_refuses_a_nil_owner() {
    let error = valid_envelope(|envelope| envelope.subject_owner = Some(Uuid::nil()))
        .check()
        .unwrap_err();
    assert_eq!(error, EnvelopeError::InvalidSubjectOwner);
}

#[test]
fn an_envelope_refuses_a_trace_parent_that_is_not_a_w3c_traceparent() {
    let error = valid_envelope(|envelope| envelope.trace_parent = Some("00-abc-def-01"))
        .check()
        .unwrap_err();
    assert_eq!(error, EnvelopeError::InvalidTraceParent);
}

#[test]
fn check_subject_type_allowed_admits_a_pattern_match_and_refuses_a_mismatch() {
    let event_type = GtsTypeId::new(ENVELOPE_EVENT_TYPE);
    let accounts = GtsIdPattern::try_new("gts.acme.crm.accounts.*").unwrap();

    let envelope = valid_envelope(|_| ());
    assert_eq!(
        envelope.check_subject_type_allowed(&event_type, std::slice::from_ref(&accounts)),
        Ok(())
    );

    let invoices = GtsIdPattern::try_new("gts.acme.crm.invoices.*").unwrap();
    let mismatched = envelope
        .check_subject_type_allowed(&event_type, std::slice::from_ref(&invoices))
        .unwrap_err();
    assert_eq!(
        mismatched,
        EnvelopeError::SubjectTypeNotAllowed {
            event_type: ENVELOPE_EVENT_TYPE.to_owned()
        }
    );

    let not_an_id = valid_envelope(|envelope| envelope.subject_type = "abc");
    assert_eq!(
        not_an_id.check_subject_type_allowed(&event_type, std::slice::from_ref(&accounts)),
        Err(EnvelopeError::InvalidSubjectType {
            detail: "must be a valid GTS id".to_owned()
        })
    );

    let instance = valid_envelope(|envelope| {
        envelope.subject_type = "gts.acme.crm.accounts.tenant.v1~a.b.c.d.v1.0"
    });
    assert_eq!(
        instance.check_subject_type_allowed(&event_type, std::slice::from_ref(&accounts)),
        Err(EnvelopeError::InvalidSubjectType {
            detail: "must be a GTS type id (trailing '~') - subject_type names a kind of \
                     entity, not one instance of it"
                .to_owned()
        })
    );
}

// -- check_values: the four index-less value rules, in one order -------------

#[test]
fn check_values_ignores_the_tenant_and_owner_members() {
    // The indexed tenant/owner refusals are the caller's: they name the event's
    // position in its request, which the envelope does not know.
    let checked = valid_envelope(|envelope| {
        envelope.subject_tenant = Uuid::nil();
        envelope.subject_owner = Some(Uuid::nil());
    })
    .check_values();
    assert_eq!(checked, Ok(()));
}

#[test]
fn check_values_refuses_a_source_before_its_subject() {
    let error = valid_envelope(|envelope| {
        envelope.source = Some("PLANTED-\u{e9}");
        envelope.subject = "";
    })
    .check_values()
    .unwrap_err();
    assert_eq!(
        text_error(&error),
        (
            "source",
            Rule::Encoding,
            "must contain only printable ASCII (0x20-0x7E)"
        )
    );
}

#[test]
fn check_values_refuses_a_subject_before_its_subject_type() {
    let error = valid_envelope(|envelope| {
        envelope.subject = "";
        envelope.subject_type = "abc";
    })
    .check_values()
    .unwrap_err();
    assert_eq!(
        text_error(&error),
        ("subject", Rule::Length, "must be 1-1024 bytes, got 0")
    );
}

#[test]
fn check_values_refuses_the_subject_type_before_its_trace_parent() {
    let error = valid_envelope(|envelope| {
        envelope.subject_type = "abc";
        envelope.trace_parent = Some("00-abc-def-01");
    })
    .check_values()
    .unwrap_err();
    assert_eq!(
        error,
        EnvelopeError::InvalidSubjectType {
            detail: "must be a valid GTS id".to_owned()
        }
    );
}

#[test]
fn check_values_refuses_a_trace_parent_that_is_not_a_w3c_traceparent() {
    let error = valid_envelope(|envelope| envelope.trace_parent = Some("00-abc-def-01"))
        .check_values()
        .unwrap_err();
    assert_eq!(error, EnvelopeError::InvalidTraceParent);
}
