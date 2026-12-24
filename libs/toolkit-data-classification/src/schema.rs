//! Reads the marks of a schema and applies them to a value.
//!
//! Several schema nodes can describe the same field: one per level of a type
//! chain, and the branches of `anyOf` and similar keywords. A [`Place`] is a
//! field together with all of these nodes. All branches count, also the ones
//! that do not match a value, so a value can be hidden without need but is not
//! shown by mistake.

use std::any::TypeId;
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
    schema: Value,
    /// Compiled `patternProperties`; `None` if Rust cannot compile the pattern.
    patterns: HashMap<String, Option<Regex>>,
    /// Names in the schema that are misprints when they are used as a keyword.
    misprints: HashSet<String>,
}

impl SchemaClassification {
    /// Reads a JSON Schema.
    ///
    /// A `$ref` can only lead to a place in the same document. Everything around
    /// another `$ref` counts as `secret`, because the target can contain a
    /// stricter class. For a GTS type, use the resolved schema.
    #[must_use]
    pub fn new(schema: Value) -> Self {
        let mut classification = Self {
            schema: Value::Null,
            patterns: HashMap::new(),
            misprints: HashSet::new(),
        };
        classification.collect_names(&schema);
        classification.schema = schema;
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
            inspector.visit(&place, "");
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
        };
        redactor.visit(&self.place([&self.schema], None), value, "");
    }

    fn collect_names(&mut self, value: &Value) {
        match value {
            Value::Object(map) => {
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
                    self.collect_names(value);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| self.collect_names(item)),
            _ => {}
        }
    }

    fn locate(&self, root: &str) -> Option<Place<'_>> {
        if !root.is_empty() && !root.starts_with('/') {
            return None;
        }
        let mut place = self.place([&self.schema], None);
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
            if let Some(target) = node.get("$ref").and_then(Value::as_str) {
                if let Some(schema) = self.follow(target) {
                    queue.push(schema);
                } else {
                    place.add_issue(IssueKind::UnresolvedRef(target.to_owned()));
                }
            }
            // Their target depends on the path of the evaluation.
            for keyword in ["$dynamicRef", "$recursiveRef"] {
                if let Some(target) = node.get(keyword).and_then(Value::as_str) {
                    place.add_issue(IssueKind::UnresolvedRef(target.to_owned()));
                }
            }
            for keyword in ["allOf", "anyOf", "oneOf"] {
                queue.extend(
                    node.get(keyword)
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten(),
                );
            }
            queue.extend(["if", "then", "else"].iter().filter_map(|k| node.get(*k)));
            for keyword in ["dependencies", "dependentSchemas"] {
                queue.extend(object(node, keyword).into_iter().flat_map(Map::values));
            }
            place.nodes.push(node);
        }
        place
    }

    /// The target of a `$ref` in this document. A `$ref` is a URI, so names in
    /// it can be percent-encoded.
    fn follow(&self, target: &str) -> Option<&Value> {
        let pointer = percent_decode_str(target.strip_prefix('#')?)
            .decode_utf8()
            .ok()?;
        self.schema.pointer(&pointer)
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
                match self.patterns.get(pattern) {
                    Some(Some(regex)) if regex.is_match(name) => {
                        schemas.push(schema);
                        is_named = true;
                    }
                    Some(Some(_)) => {}
                    // It is not known if the pattern matches, so its schema
                    // counts, and the one of all other names counts too.
                    _ => schemas.push(schema),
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
            schemas.extend(node.get("contains"));
            if let Some(schema) = node.get("unevaluatedItems").filter(|s| s.is_object())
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
                .any(|pattern| {
                    matches!(self.patterns.get(pattern), Some(Some(regex)) if regex.is_match(name))
                })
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
                .and_then(|target| self.follow(target));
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

    fn visit(&mut self, place: &Place<'a>, location: &str) {
        for issue in &place.issues {
            self.report(location, issue.clone());
        }
        let class = if place.opaque_paths.is_empty() {
            place.class
        } else {
            place.class.max(Some(DataClass::Pii))
        };
        self.result.strictest = self.result.strictest.max(class.unwrap_or_default());
        if place.is_unclassified() {
            self.result.unclassified.push(location.to_owned());
        }

        let mut nodes: Vec<_> = place.nodes.iter().map(|n| ptr::from_ref(*n)).collect();
        nodes.sort_unstable();
        // A field without nodes has nothing below it.
        if !nodes.is_empty() && self.seen.insert((nodes, place.class)) {
            self.visit_children(place, location);
        }
    }

    fn visit_children(&mut self, place: &Place<'a>, location: &str) {
        let names: BTreeSet<&String> = place
            .nodes
            .iter()
            .filter_map(|node| object(node, "properties"))
            .flat_map(Map::keys)
            .collect();
        for name in names {
            let schemas = self.classification.property_schemas(place, name);
            self.visit_child(place, schemas, &join_pointer(location, name));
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
        self.visit_child(place, any_name.collect(), &format!("{location}/*"));

        let tuple_len = place
            .nodes
            .iter()
            .flat_map(|node| [node.get("items"), node.get("prefixItems")])
            .filter_map(|items| items.and_then(Value::as_array).map(Vec::len))
            .max()
            .unwrap_or(0);
        for index in 0..tuple_len {
            let schemas = self.classification.element_schemas(place, index);
            self.visit_child(place, schemas, &format!("{location}/{index}"));
        }
        let schemas = self.classification.element_schemas(place, tuple_len);
        self.visit_child(place, schemas, &format!("{location}/*"));
    }

    fn visit_child(&mut self, parent: &Place<'a>, schemas: Vec<&'a Value>, location: &str) {
        // `false` allows no value, so there is nothing to classify.
        if schemas.iter().all(|schema| **schema == Value::Bool(false)) {
            return;
        }
        let child = self.classification.place(schemas, parent.class);
        self.visit(&child, location);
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
        if self.is_instance && self.differs_from_schema(place, value) {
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
                    if hides_undeclared && schemas.is_empty() {
                        self.hide(value, &join_pointer(location, name));
                        continue;
                    }
                    let child = self.classification.place(schemas, place.class);
                    self.visit(&child, value, &join_pointer(location, name));
                }
            }
            Value::Array(elements) => {
                for (index, value) in elements.iter_mut().enumerate() {
                    let schemas = self.classification.element_schemas(place, index);
                    let child = self.classification.place(schemas, place.class);
                    self.visit(&child, value, &format!("{location}/{index}"));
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
            _ => place.has_type() && !place.expects(value),
        }
    }

    /// The strictest class that the schema gives to a part of the field.
    fn strictest_part(&self, place: &Place<'a>) -> DataClass {
        let mut inspector = Inspector::new(self.classification);
        inspector.visit_children(place, "");
        inspector.result.strictest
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
                }
            }
            Value::Array(elements) => {
                let selected = list_index(name);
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
