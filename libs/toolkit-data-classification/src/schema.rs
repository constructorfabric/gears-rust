//! Reads the marks of a schema and applies them to a value.
//!
//! Several schema nodes can describe the same field: one per level of a type
//! chain, and the branches of `anyOf` and similar keywords. A [`Place`] is a
//! field together with all of these nodes. All branches count, also the ones
//! that do not match a value, so a value can be hidden without need but is not
//! shown by mistake.

use std::any::TypeId;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ptr;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use percent_encoding::percent_decode_str;
use regex::Regex;
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde_json::{Map, Value};

use crate::lint::{is_misprint, is_unknown_platform_keyword};
use crate::{
    DataClass, Issue, IssueKind, KEYWORD, Mark, is_mark_among_properties, join_pointer, parse_mark,
    pointer_segments,
};

type Node = Map<String, Value>;

/// The schemas of Rust types, see [`SchemaClassification::of`].
static RUST_TYPES: LazyLock<RwLock<HashMap<TypeId, Arc<SchemaClassification>>>> =
    LazyLock::new(RwLock::default);

/// The result of [`SchemaClassification::inspect`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inspection {
    /// Marks that cannot be used. Their fields count as `secret`.
    pub issues: Vec<Issue>,
    /// The declared fields without a class, which are therefore public. A type
    /// can check in a test that it has forgotten none. `public` on an object does
    /// not count for its fields here, so a new field in it is listed. A field
    /// that is not in the schema, such as one with `#[schemars(skip)]`, is
    /// public too but cannot be listed.
    pub unclassified: Vec<String>,
    /// The strictest class below the root. An opaque value counts as `pii`.
    pub strictest: DataClass,
}

/// The classes of the fields in one schema.
///
/// `root` in the methods is the JSON Pointer of the part to look at in an
/// instance of the type, for example `/data` in an event, or an empty text for
/// all of it. It can only name properties.
#[derive(Debug, Clone)]
pub struct SchemaClassification {
    /// In an `Arc`, so that the addresses of the nodes stay the same in a clone.
    schema: Arc<Value>,
    /// Compiled `patternProperties`; `None` if Rust cannot compile the pattern.
    patterns: HashMap<String, Option<Regex>>,
    /// Names in the schema that are misprints when they are used as a keyword.
    misprints: HashSet<String>,
    /// Where the document starts that a `$ref` belongs to, for each node inside an
    /// embedded document with its own `$id`.
    bases: HashMap<usize, String>,
    /// The strictest class in a node, in everything below it, and in what it refers
    /// to. Nodes without a class are missing. This and the next field are computed
    /// once: a schema can combine its nodes in more ways than anybody can visit.
    strictest: HashMap<usize, DataClass>,
    /// The same only for the parts of the value: its properties and elements.
    strictest_part: HashMap<usize, DataClass>,
}

/// How many fields [`SchemaClassification::inspect`] visits. A type has far fewer.
const MAX_INSPECTED_FIELDS: usize = 10_000;

impl SchemaClassification {
    /// Reads a JSON Schema.
    ///
    /// A `$ref` can only lead to a place in the same document. Everything around
    /// another `$ref` counts as `secret`, because the target can contain a
    /// stricter class. For a GTS type, use the resolved schema.
    #[must_use]
    pub fn new(schema: Value) -> Self {
        let schema = Arc::new(schema);
        let mut classification = Self {
            schema: Arc::clone(&schema),
            patterns: HashMap::new(),
            misprints: HashSet::new(),
            bases: HashMap::new(),
            strictest: HashMap::new(),
            strictest_part: HashMap::new(),
        };
        let mut nodes = Vec::new();
        classification.collect(&schema, &mut String::new(), "", &mut nodes);
        classification.collect_classes(&nodes);
        classification
    }

    /// Reads the marks of a Rust type. The result is kept, so later calls are
    /// cheap.
    ///
    /// It uses the schema of the serialized form. The one that
    /// `schemars::schema_for!` gives describes the input: it can have other
    /// names, and it misses fields that are only written.
    #[must_use]
    pub fn of<T: JsonSchema + ?Sized + 'static>() -> Arc<Self> {
        let id = TypeId::of::<T>();
        if let Some(known) = RUST_TYPES
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
        {
            return Arc::clone(known);
        }
        let schema = SchemaSettings::default()
            .for_serialize()
            .into_generator()
            .into_root_schema_for::<T>();
        let classification = Arc::new(Self::new(schema.to_value()));
        RUST_TYPES
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, Arc::clone(&classification));
        classification
    }

    /// Lists mistakes, the fields without a class, and the strictest class.
    #[must_use]
    pub fn inspect(&self, root: &str) -> Inspection {
        let mut inspector = Inspector::new(self);
        if let Some(place) = self.locate(root) {
            inspector.visit_all(place);
        } else {
            inspector.report("", IssueKind::RootNotFound);
            inspector.result.strictest = DataClass::Secret;
        }
        inspector.result
    }

    /// Replaces every part of `value` that is stricter than `visible` with
    /// `mask`. Returns the paths of the replaced parts, sorted and relative to
    /// `value`. The paths contain the keys of maps, which can be personal.
    ///
    /// `value` is the part of the instance at `root`. If the schema does not
    /// declare `root`, the call is wrong and all of `value` is replaced.
    pub fn redact(
        &self,
        root: &str,
        value: &mut Value,
        visible: DataClass,
        mask: &Value,
    ) -> Vec<String> {
        let mut redactor = Redactor {
            classification: self,
            visible,
            mask,
            is_instance: false,
            hidden: BTreeSet::new(),
            tried: HashSet::new(),
        };
        match self.locate(root) {
            Some(place) => redactor.visit(&place, value, ""),
            None => redactor.hide(value, ""),
        }
        redactor.hidden.into_iter().collect()
    }

    /// The same as [`redact`](Self::redact) for a whole value that has just been
    /// serialized from the Rust type of this schema.
    ///
    /// If such a value differs from its schema, the type keeps something out of the
    /// schema, for example with `#[schemars(skip)]`. Nobody could classify it, so
    /// it is hidden. In a stored document it can be a field of a newer version,
    /// which `redact` shows.
    pub(crate) fn redact_instance(&self, value: &mut Value, visible: DataClass, mask: &Value) {
        let mut redactor = Redactor {
            classification: self,
            visible,
            mask,
            is_instance: visible < DataClass::Secret,
            hidden: BTreeSet::new(),
            tried: HashSet::new(),
        };
        redactor.visit(&self.place([&*self.schema], None), value, "");
    }

    /// The parts of `default` that a reader may not see, for the node `schema` of this
    /// document.
    pub(crate) fn hidden_in_default(&self, schema: &Value, default: &Value) -> Vec<Value> {
        let place = self.place([schema], None);
        // The mistake is reported, and the class of the value is not known.
        if !place.issues.is_empty() {
            return Vec::new();
        }
        let mut redactor = Redactor {
            classification: self,
            visible: DataClass::Public,
            mask: &Value::Null,
            is_instance: false,
            hidden: BTreeSet::new(),
            tried: HashSet::new(),
        };
        redactor.visit(&place, &mut default.clone(), "");
        let hidden = redactor.hidden.iter();
        hidden
            .filter_map(|path| default.pointer(path).cloned())
            .collect()
    }

    /// The document, whose nodes the other methods refer to.
    pub(crate) fn schema(&self) -> &Value {
        &self.schema
    }

    /// Finds the names and all nodes of the document. `base` is the location of the
    /// innermost document with an `$id` around `value`.
    fn collect<'a>(
        &mut self,
        value: &'a Value,
        location: &mut String,
        base: &str,
        nodes: &mut Vec<&'a Node>,
    ) {
        match value {
            Value::Object(map) => {
                nodes.push(map);
                let has_id = map
                    .get("$id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.starts_with('#'));
                let base = if has_id { &location.clone() } else { base };
                if !base.is_empty() {
                    self.bases.insert(address(map), base.to_owned());
                }
                for pattern in object(map, "patternProperties")
                    .into_iter()
                    .flat_map(Map::keys)
                {
                    if !self.patterns.contains_key(pattern) {
                        self.patterns
                            .insert(pattern.clone(), Regex::new(pattern).ok());
                    }
                }
                for (name, value) in map {
                    if is_misprint(name) {
                        self.misprints.insert(name.clone());
                    }
                    let length = location.len();
                    *location = join_pointer(location, name);
                    self.collect(value, location, base, nodes);
                    location.truncate(length);
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    let length = location.len();
                    *location = join_pointer(location, &index.to_string());
                    self.collect(item, location, base, nodes);
                    location.truncate(length);
                }
            }
            _ => {}
        }
    }

    /// Computes `strictest` and `strictest_part`. The class of a node goes to every
    /// node that uses it, first `secret` and then `pii`, so each node is reached at
    /// most once for each class.
    fn collect_classes(&mut self, nodes: &[&Node]) {
        let mut own = Vec::new();
        let mut users: HashMap<usize, Vec<usize>> = HashMap::new();
        for node in nodes {
            let mut place = Place::default();
            self.read_marks(node, &mut place);
            let schemas = self.schemas_of_the_field(node, &mut place);
            own.push((address(node), place.strictest()));
            for used in schemas
                .into_iter()
                .chain(schemas_of_the_parts(node))
                .chain(schemas_of_something_else(node))
                .filter_map(Value::as_object)
            {
                users.entry(address(used)).or_default().push(address(node));
            }
        }
        for class in [DataClass::Secret, DataClass::Pii] {
            let mut queue: Vec<usize> = own
                .iter()
                .filter(|(_, own)| *own == class)
                .map(|(node, _)| *node)
                .collect();
            while let Some(node) = queue.pop() {
                if let Entry::Vacant(entry) = self.strictest.entry(node) {
                    entry.insert(class);
                    queue.extend(users.get(&node).into_iter().flatten());
                }
            }
        }
        for node in nodes {
            let parts = schemas_of_the_parts(node);
            if let Some(class) = parts.filter_map(|schema| self.strictest_in(schema)).max() {
                self.strictest_part.insert(address(node), class);
            }
        }
    }

    /// The strictest class anywhere in `schema`, if it is not `public`.
    fn strictest_in(&self, schema: &Value) -> Option<DataClass> {
        self.strictest.get(&address(schema.as_object()?)).copied()
    }

    fn locate(&self, root: &str) -> Option<Place<'_>> {
        if !root.is_empty() && !root.starts_with('/') {
            return None;
        }
        let mut place = self.place([&*self.schema], None);
        for segment in pointer_segments(root) {
            let schemas = self.property_schemas(&place, &segment);
            if schemas.is_empty() {
                return None;
            }
            let mut child = self.place(schemas, place.class);
            child.issues.append(&mut place.issues);
            for path in &place.opaque_paths {
                match path.split_first() {
                    Some((name, [])) if *name == segment => {
                        child.class = child.class.max(Some(DataClass::Pii));
                    }
                    Some((name, rest)) if *name == segment => {
                        child.opaque_paths.push(rest.to_vec());
                    }
                    _ => {}
                }
            }
            place = child;
        }
        Some(place)
    }

    /// Collects every node that describes the same field as `schemas`.
    /// `around` is the class of the object or the list that contains the field.
    fn place<'a>(
        &'a self,
        schemas: impl IntoIterator<Item = &'a Value>,
        around: Option<DataClass>,
    ) -> Place<'a> {
        let mut place = Place {
            // `public` around a field hides nothing, and it must not make a
            // forgotten field look classified.
            class: around.filter(|class| *class > DataClass::Public),
            ..Place::default()
        };
        let mut queue: Vec<&Value> = schemas.into_iter().collect();
        let mut seen = HashSet::new();
        while let Some(schema) = queue.pop() {
            let Value::Object(node) = schema else {
                continue;
            };
            if !seen.insert(ptr::from_ref(node)) {
                continue;
            }
            self.read_marks(node, &mut place);
            queue.extend(self.schemas_of_the_field(node, &mut place));
            // They do not describe the value itself, so they are no `nodes`. A name or
            // an embedded text cannot be hidden without the whole value.
            let aside = schemas_of_something_else(node)
                .filter_map(|schema| self.strictest_in(schema))
                .max();
            place.class = place.class.max(aside);
            place.nodes.push(node);
        }
        place
    }

    /// The schemas that `node` applies to the same field.
    fn schemas_of_the_field<'a>(&'a self, node: &'a Node, place: &mut Place<'_>) -> Vec<&'a Value> {
        let mut schemas = Vec::new();
        if let Some(target) = node.get("$ref") {
            if let Some(schema) = target.as_str().and_then(|target| self.follow(node, target)) {
                schemas.push(schema);
            } else {
                place.add_issue(IssueKind::UnresolvedRef(text_of(target)));
            }
        }
        // Their target depends on the path of the evaluation.
        for keyword in ["$dynamicRef", "$recursiveRef"] {
            if let Some(target) = node.get(keyword) {
                place.add_issue(IssueKind::UnresolvedRef(text_of(target)));
            }
        }
        for keyword in ["allOf", "anyOf", "oneOf"] {
            match node.get(keyword) {
                None => {}
                Some(Value::Array(branches)) => schemas.extend(branches),
                Some(_) => place.add_issue(IssueKind::MalformedKeyword(keyword.to_owned())),
            }
        }
        schemas.extend(["if", "then", "else"].iter().filter_map(|k| node.get(*k)));
        for keyword in ["dependencies", "dependentSchemas"] {
            schemas.extend(object(node, keyword).into_iter().flat_map(Map::values));
        }
        schemas
    }

    /// The target of the `$ref` of `node` in this document. A `$ref` is a URI, so
    /// names in it can be percent-encoded.
    fn follow(&self, node: &Node, target: &str) -> Option<&Value> {
        let pointer = percent_decode_str(target.strip_prefix('#')?)
            .decode_utf8()
            .ok()
            .filter(|pointer| pointer.is_empty() || pointer.starts_with('/'))?;
        match self.bases.get(&address(node)) {
            Some(base) => self.schema.pointer(&format!("{base}{pointer}")),
            None => self.schema.pointer(&pointer),
        }
    }

    /// Whether `name` matches `pattern`. `None` if this is not certain, because Rust
    /// cannot compile the pattern, or reads it differently than a JSON Schema does.
    fn matches(&self, pattern: &str, name: &str) -> Option<bool> {
        let regex = self.patterns.get(pattern)?.as_ref()?;
        // Only in Rust, `\w` and the like know more than ASCII ...
        let depends_on_unicode = !name.is_ascii()
            && ["\\w", "\\d", "\\s", "\\b"]
                .iter()
                .any(|class| pattern.to_ascii_lowercase().contains(class));
        // ... and these have a meaning inside of `[...]`.
        let has_rust_syntax = ["[:", "&&", "--", "~~"]
            .iter()
            .any(|syntax| pattern.contains(syntax));
        (!depends_on_unicode && !has_rust_syntax).then(|| regex.is_match(name))
    }

    fn read_marks(&self, node: &Node, place: &mut Place<'_>) {
        match node.get(KEYWORD).map(parse_mark) {
            None => {}
            Some(Ok(Mark::Class(class))) => place.class = place.class.max(Some(class)),
            Some(Ok(Mark::Opaque(paths))) => place.opaque_paths.extend(
                paths
                    .into_iter()
                    .map(|path| pointer_segments(path).collect::<Vec<_>>()),
            ),
            Some(Err(found)) => place.add_issue(IssueKind::InvalidMark(found)),
        }
        if !self.misprints.is_empty() {
            for keyword in node.keys().filter(|k| self.misprints.contains(*k)) {
                place.add_issue(IssueKind::MisspelledKeyword(keyword.clone()));
            }
        }
        for keyword in node.keys().filter(|k| is_unknown_platform_keyword(k)) {
            place.add_issue(IssueKind::UnknownKeyword(keyword.clone()));
        }
        if let Some(properties) = object(node, "properties") {
            for name in self
                .misprints
                .iter()
                .map(String::as_str)
                .chain([KEYWORD])
                .filter(|name| properties.get(*name).is_some_and(is_mark_among_properties))
            {
                place.add_issue(IssueKind::MarkAmongProperties(name.to_owned()));
            }
        }
    }

    fn property_schemas<'a>(&self, place: &Place<'a>, name: &str) -> Vec<&'a Value> {
        let mut schemas = Vec::new();
        for node in &place.nodes {
            let property = object(node, "properties").and_then(|p| p.get(name));
            schemas.extend(property);
            let mut is_named = property.is_some();
            for (pattern, schema) in object(node, "patternProperties").into_iter().flatten() {
                match self.matches(pattern, name) {
                    Some(true) => {
                        schemas.push(schema);
                        is_named = true;
                    }
                    Some(false) => {}
                    // Its schema counts, and the one of all other names counts too.
                    None => schemas.push(schema),
                }
            }
            if !is_named {
                schemas.extend(node.get("additionalProperties").filter(|s| s.is_object()));
            }
            if let Some(schema) = node.get("unevaluatedProperties").filter(|s| s.is_object())
                && !self.evaluates(node, &|node| self.declares_property(node, name))
            {
                schemas.push(schema);
            }
        }
        schemas
    }

    /// The schemas of the list element at `index`.
    fn element_schemas<'a>(&self, place: &Place<'a>, index: usize) -> Vec<&'a Value> {
        let mut schemas = Vec::new();
        for node in &place.nodes {
            let (tuple, rest) = tuple_and_rest(node);
            schemas.extend(tuple.and_then(|tuple| tuple.get(index)).or(rest));
            schemas.extend(node.get("contains").filter(|schema| !is_false(schema)));
            if let Some(schema) = node
                .get("unevaluatedItems")
                .filter(|schema| schema.is_object() || is_false(schema))
                && !self.evaluates(node, &|node| {
                    let (tuple, rest) = tuple_and_rest(node);
                    rest.is_some() || tuple.is_some_and(|tuple| index < tuple.len())
                })
            {
                schemas.push(schema);
            }
        }
        schemas
    }

    fn declares_property(&self, node: &Node, name: &str) -> bool {
        node.contains_key("additionalProperties")
            || object(node, "properties").is_some_and(|p| p.contains_key(name))
            || object(node, "patternProperties")
                .into_iter()
                .flat_map(Map::keys)
                .any(|pattern| self.matches(pattern, name) == Some(true))
    }

    /// Whether `covers` is true for `node` or for a schema that always applies
    /// together with it. Then the `unevaluated…` keywords of `node` do not
    /// apply. A branch that applies only to some values does not count, so in
    /// doubt their class is used.
    fn evaluates(&self, node: &Node, covers: &dyn Fn(&Node) -> bool) -> bool {
        let mut queue = vec![node];
        let mut seen = HashSet::new();
        while let Some(node) = queue.pop() {
            if !seen.insert(ptr::from_ref(node)) {
                continue;
            }
            if covers(node) {
                return true;
            }
            let target = node
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|target| self.follow(node, target));
            let all_of = node.get("allOf").and_then(Value::as_array);
            queue.extend(
                target
                    .into_iter()
                    .chain(all_of.into_iter().flatten())
                    .filter_map(Value::as_object),
            );
        }
        false
    }
}

/// Identifies a node, as long as the document exists.
fn address(node: &Node) -> usize {
    ptr::from_ref(node).addr()
}

fn is_false(schema: &Value) -> bool {
    *schema == Value::Bool(false)
}

/// A text without quotes, and everything else as JSON.
fn text_of(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

/// The schemas of the properties and elements of a value.
fn schemas_of_the_parts(node: &Node) -> impl Iterator<Item = &Value> {
    let named = ["properties", "patternProperties"]
        .into_iter()
        .filter_map(|keyword| object(node, keyword))
        .flat_map(Map::values);
    let others = [
        "additionalProperties",
        "unevaluatedProperties",
        "items",
        "prefixItems",
        "additionalItems",
        "contains",
        "unevaluatedItems",
    ];
    let others = others.into_iter().filter_map(|keyword| node.get(keyword));
    named.chain(others.flat_map(|schemas| match schemas {
        Value::Array(schemas) => schemas.as_slice(),
        schema => std::slice::from_ref(schema),
    }))
}

/// The schemas of the names of the properties and of the content of a text, and the
/// one that must not fit. A class in the last one makes no sense, so it is safer to
/// use it.
fn schemas_of_something_else(node: &Node) -> impl Iterator<Item = &Value> {
    ["propertyNames", "contentSchema", "not"]
        .into_iter()
        .filter_map(|keyword| node.get(keyword))
}

fn object<'a>(node: &'a Node, keyword: &str) -> Option<&'a Node> {
    node.get(keyword).and_then(Value::as_object)
}

fn describes_properties(node: &Node) -> bool {
    node.contains_key("properties")
        || node.contains_key("patternProperties")
        || ["additionalProperties", "unevaluatedProperties"]
            .iter()
            .any(|keyword| {
                matches!(
                    node.get(*keyword),
                    Some(Value::Object(_) | Value::Bool(false))
                )
            })
}

fn describes_elements(node: &Node) -> bool {
    ["items", "prefixItems", "unevaluatedItems"]
        .iter()
        .any(|keyword| node.contains_key(*keyword))
}

/// Whether `value` has the JSON type `name`. All numbers count as one type.
fn is_of_type(value: &Value, name: &Value) -> bool {
    let expected = name.as_str();
    match value {
        Value::Null => expected == Some("null"),
        Value::Bool(_) => expected == Some("boolean"),
        Value::Number(_) => matches!(expected, Some("number" | "integer")),
        Value::String(_) => expected == Some("string"),
        Value::Array(_) => expected == Some("array"),
        Value::Object(_) => expected == Some("object"),
    }
}

/// The schemas of the first list elements, and the one of all others.
fn tuple_and_rest(node: &Node) -> (Option<&Vec<Value>>, Option<&Value>) {
    match node.get("items") {
        Some(Value::Array(tuple)) => (Some(tuple), node.get("additionalItems")),
        items => (node.get("prefixItems").and_then(Value::as_array), items),
    }
}

/// The number of elements of a tuple.
fn tuple_length(node: &Node) -> Option<usize> {
    match tuple_and_rest(node) {
        (Some(tuple), None | Some(Value::Bool(false))) => Some(tuple.len()),
        _ => None,
    }
}

/// `segment` as the index of a list element.
fn list_index(segment: &str) -> Option<usize> {
    segment
        .parse()
        .ok()
        .filter(|index: &usize| index.to_string() == segment)
}

/// A field and everything the schema says about it.
#[derive(Debug, Default)]
struct Place<'a> {
    nodes: Vec<&'a Node>,
    /// The strictest class of the field and of everything around it.
    class: Option<DataClass>,
    /// The segments of each path to a personal part.
    opaque_paths: Vec<Vec<String>>,
    issues: Vec<IssueKind>,
}

impl Place<'_> {
    /// A mark that cannot be read can mean any class.
    fn add_issue(&mut self, issue: IssueKind) {
        self.issues.push(issue);
        self.class = Some(DataClass::Secret);
    }

    /// The strictest class of the field itself. An opaque value counts as `pii`.
    fn strictest(&self) -> DataClass {
        let opaque = (!self.opaque_paths.is_empty()).then_some(DataClass::Pii);
        self.class.max(opaque).unwrap_or_default()
    }

    fn describes_properties(&self) -> bool {
        self.nodes.iter().any(|node| describes_properties(node))
    }

    fn describes_elements(&self) -> bool {
        self.nodes.iter().any(|node| describes_elements(node))
    }

    fn has_type(&self) -> bool {
        self.nodes.iter().any(|node| {
            ["type", "const", "enum"]
                .iter()
                .any(|keyword| node.contains_key(*keyword))
        })
    }

    /// Whether the schema says that there are no properties beside the declared
    /// ones.
    fn forbids_other_properties(&self) -> bool {
        self.nodes.iter().any(|node| {
            ["additionalProperties", "unevaluatedProperties"]
                .iter()
                .any(|keyword| node.get(*keyword) == Some(&Value::Bool(false)))
        })
    }

    /// Whether the schema describes an object and does not say that there can be
    /// more properties than the declared ones.
    fn lists_all_properties(&self) -> bool {
        self.expects(&Value::Object(Map::new()))
            && !self.nodes.iter().any(|node| {
                ["additionalProperties", "unevaluatedProperties"]
                    .iter()
                    .any(|keyword| {
                        matches!(
                            node.get(*keyword),
                            Some(Value::Object(_) | Value::Bool(true))
                        )
                    })
            })
    }

    /// Whether a node says that the field can have a value of this JSON type. A
    /// node that says nothing about the type, such as `{}`, does not count.
    fn expects(&self, value: &Value) -> bool {
        self.nodes.iter().any(|node| {
            if let Some(types) = node.get("type") {
                return match types {
                    Value::Array(types) => types.iter().any(|name| is_of_type(value, name)),
                    name => is_of_type(value, name),
                };
            }
            node.get("const") == Some(value)
                || node
                    .get("enum")
                    .and_then(Value::as_array)
                    .is_some_and(|values| values.contains(value))
                || match value {
                    Value::Object(_) => describes_properties(node),
                    Value::Array(_) => describes_elements(node),
                    _ => false,
                }
        })
    }

    /// Whether the schema lists the possible values, and `value` is none of them.
    fn excludes(&self, value: &Value) -> bool {
        let mut lists = self.nodes.iter().filter(|node| {
            node.contains_key("const")
                || node.contains_key("enum")
                || node.get("type").is_some_and(|name| is_of_type(value, name))
        });
        let is_listed = |node: &Node| {
            let mut values = node
                .get("enum")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .chain(node.get("const"));
            !(node.contains_key("const") || node.contains_key("enum"))
                || values.any(|listed| listed == value)
        };
        lists.clone().next().is_some() && !lists.any(|node| is_listed(node))
    }

    /// Whether the field has neither a class nor parts that can have one.
    fn is_unclassified(&self) -> bool {
        if self.class.is_some() || !self.opaque_paths.is_empty() {
            return false;
        }
        let mut types = self
            .nodes
            .iter()
            .filter_map(|node| node.get("type"))
            .flat_map(|types| match types {
                Value::Array(types) => types.as_slice(),
                single => std::slice::from_ref(single),
            })
            .filter_map(Value::as_str)
            .peekable();
        if types.peek().is_none() {
            return !self.describes_properties() && !self.describes_elements();
        }
        types.any(|name| match name {
            "null" => false,
            "object" => !self.describes_properties(),
            "array" => !self.describes_elements(),
            _ => true,
        })
    }
}

struct Inspector<'a> {
    classification: &'a SchemaClassification,
    /// Places that were visited, so recursive types end.
    seen: HashSet<(Vec<*const Node>, Option<DataClass>)>,
    result: Inspection,
}

impl<'a> Inspector<'a> {
    fn new(classification: &'a SchemaClassification) -> Self {
        Self {
            classification,
            seen: HashSet::new(),
            result: Inspection::default(),
        }
    }

    fn report(&mut self, location: &str, kind: IssueKind) {
        self.result.issues.push(Issue {
            location: location.to_owned(),
            kind,
        });
    }

    /// Visits `place` and everything below it, without recursion: a chain of
    /// definitions can be longer than the stack.
    fn visit_all(&mut self, place: Place<'a>) {
        let mut queue = vec![(place, String::new())];
        let mut visited = 0;
        while let Some((place, location)) = queue.pop() {
            visited += 1;
            if visited > MAX_INSPECTED_FIELDS {
                self.report("", IssueKind::TooManyFields);
                self.result.strictest = DataClass::Secret;
                return;
            }
            let children = self.visit(&place, &location);
            queue.extend(children.into_iter().rev());
        }
    }

    /// Returns the children, if they were not visited before.
    fn visit(&mut self, place: &Place<'a>, location: &str) -> Vec<(Place<'a>, String)> {
        for issue in &place.issues {
            self.report(location, issue.clone());
        }
        self.result.strictest = self.result.strictest.max(place.strictest());
        if place.is_unclassified() {
            self.result.unclassified.push(location.to_owned());
        }

        let mut nodes: Vec<_> = place.nodes.iter().map(|n| ptr::from_ref(*n)).collect();
        nodes.sort_unstable();
        // A field without nodes has nothing below it.
        if !nodes.is_empty() && self.seen.insert((nodes, place.class)) {
            self.children(place, location)
        } else {
            Vec::new()
        }
    }

    fn children(&self, place: &Place<'a>, location: &str) -> Vec<(Place<'a>, String)> {
        let mut children = Vec::new();
        let mut add = |schemas: Vec<&'a Value>, location: String| {
            // `false` allows no value, so there is nothing to classify.
            if !schemas.iter().all(|schema| is_false(schema)) {
                children.push((self.classification.place(schemas, place.class), location));
            }
        };
        let names: BTreeSet<&String> = place
            .nodes
            .iter()
            .filter_map(|node| object(node, "properties"))
            .flat_map(Map::keys)
            .collect();
        for name in names {
            let schemas = self.classification.property_schemas(place, name);
            add(schemas, join_pointer(location, name));
        }

        let any_name = place.nodes.iter().flat_map(|node| {
            object(node, "patternProperties")
                .into_iter()
                .flat_map(Map::values)
                .chain(
                    ["additionalProperties", "unevaluatedProperties"]
                        .iter()
                        .filter_map(|keyword| node.get(*keyword))
                        .filter(|schema| schema.is_object()),
                )
        });
        add(any_name.collect(), format!("{location}/*"));

        let tuple_len = place
            .nodes
            .iter()
            .flat_map(|node| [node.get("items"), node.get("prefixItems")])
            .filter_map(|items| items.and_then(Value::as_array).map(Vec::len))
            .max()
            .unwrap_or(0);
        for index in 0..tuple_len {
            let schemas = self.classification.element_schemas(place, index);
            add(schemas, format!("{location}/{index}"));
        }
        let schemas = self.classification.element_schemas(place, tuple_len);
        add(schemas, format!("{location}/*"));
        children
    }
}

struct Redactor<'a> {
    classification: &'a SchemaClassification,
    visible: DataClass,
    mask: &'a Value,
    /// Whether the value was just written by the type of the schema, so that a
    /// difference between them means that the type hides something from the schema.
    is_instance: bool,
    hidden: BTreeSet<String>,
    /// The locations where the rest of an opaque path, by its address, was used.
    tried: HashSet<(String, usize)>,
}

impl<'a> Redactor<'a> {
    fn hide(&mut self, value: &mut Value, location: &str) {
        *value = self.mask.clone();
        self.hidden.insert(location.to_owned());
    }

    fn visit(&mut self, place: &Place<'a>, value: &mut Value, location: &str) {
        if place.class > Some(self.visible) {
            self.hide(value, location);
            return;
        }
        // The class of a part cannot be applied to a value of another type, and
        // the part can be anywhere in it.
        if !value.is_null() && !place.expects(value) && self.strictest_part(place) > self.visible {
            self.hide(value, location);
            return;
        }
        if self.is_instance
            && (self.differs_from_schema(place, value) || self.is_unknown_variant(place, value))
        {
            self.hide(value, location);
            return;
        }
        match value {
            Value::Object(map) => {
                // Nobody knows the class of such a property, so it can be a secret.
                let hides_undeclared = self.visible < DataClass::Secret
                    && (place.forbids_other_properties()
                        || self.is_instance && place.lists_all_properties());
                for (name, value) in map {
                    let schemas = self.classification.property_schemas(place, name);
                    if hides_undeclared && schemas.is_empty() || self.is_forbidden(&schemas) {
                        self.hide(value, &join_pointer(location, name));
                        continue;
                    }
                    let child = self.classification.place(schemas, place.class);
                    self.visit(&child, value, &join_pointer(location, name));
                }
            }
            Value::Array(elements) => {
                for (index, value) in elements.iter_mut().enumerate() {
                    let location = format!("{location}/{index}");
                    let schemas = self.classification.element_schemas(place, index);
                    if self.is_forbidden(&schemas) {
                        self.hide(value, &location);
                        continue;
                    }
                    let child = self.classification.place(schemas, place.class);
                    self.visit(&child, value, &location);
                }
            }
            _ => {}
        }
        if self.visible < DataClass::Pii {
            for segments in &place.opaque_paths {
                self.hide_path(value, segments, location);
            }
        }
    }

    /// Whether every schema of a part is `false`, so the schema does not allow it.
    fn is_forbidden(&self, schemas: &[&Value]) -> bool {
        self.visible < DataClass::Secret
            && !schemas.is_empty()
            && schemas.iter().all(|schema| is_false(schema))
    }

    /// Whether `value` is a variant of an enum that is not in the schema: a property
    /// has a fixed value in all variants, and this one has another value.
    fn is_unknown_variant(&self, place: &Place<'a>, value: &Value) -> bool {
        value.as_object().is_some_and(|map| {
            map.iter().any(|(name, value)| {
                let schemas = self.classification.property_schemas(place, name);
                !schemas.is_empty()
                    && schemas
                        .iter()
                        .all(|schema| schema.get("const").is_some_and(|tag| tag != value))
            })
        })
    }

    /// Whether the type keeps a variant or an element out of the schema.
    fn differs_from_schema(&self, place: &Place<'a>, value: &Value) -> bool {
        match value {
            Value::Null => false,
            // If `serde` leaves out an element, the others move, and the classes
            // belong to other elements. With several variants, one of the others
            // can have the same length by chance.
            Value::Array(elements) if place.expects(value) => {
                let mut lengths = place
                    .nodes
                    .iter()
                    .filter_map(|node| tuple_length(node))
                    .peekable();
                lengths.peek().is_some()
                    && (lengths.clone().all(|length| length != elements.len())
                        || lengths.any(|length| length != elements.len())
                            && self.strictest_part(place) > self.visible)
            }
            _ => place.has_type() && (!place.expects(value) || place.excludes(value)),
        }
    }

    /// The strictest class that the schema gives to a part of the field.
    fn strictest_part(&self, place: &Place<'a>) -> DataClass {
        let classes = &self.classification.strictest_part;
        place
            .nodes
            .iter()
            .filter_map(|node| classes.get(&address(node)).copied())
            .max()
            .unwrap_or_default()
    }

    /// Hides what `segments` lead to in a value whose structure is not known.
    fn hide_path(&mut self, value: &mut Value, segments: &[String], location: &str) {
        if self.hidden.contains(location) {
            return;
        }
        let Some((name, rest)) = segments.split_first() else {
            self.hide(value, location);
            return;
        };
        match value {
            Value::Null => {}
            Value::Object(map) => {
                if let Some(value) = map.get_mut(name) {
                    self.hide_path(value, rest, &join_pointer(location, name));
                } else if list_index(name).is_some() && !map.is_empty() {
                    // The path expects a list.
                    self.hide(value, location);
                }
            }
            Value::Array(elements) => {
                let selected = list_index(name);
                // Below, an index can lead to the same place in several ways.
                let rest_of_path = segments.as_ptr().addr();
                if selected.is_some() && !self.tried.insert((location.to_owned(), rest_of_path)) {
                    return;
                }
                for (index, value) in elements.iter_mut().enumerate() {
                    let location = format!("{location}/{index}");
                    if selected == Some(index) {
                        self.hide_path(value, rest, &location);
                    }
                    // A number can also be a key of the objects in the list.
                    if selected.is_none() || value.get(name).is_some() {
                        self.hide_path(value, segments, &location);
                    }
                }
            }
            // Not the expected structure, so the personal part can be anywhere.
            _ => self.hide(value, location),
        }
    }
}
