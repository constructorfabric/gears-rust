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
use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde_json::{Map, Value};

use crate::lint::{is_misplaced_mark, is_misprint, is_unknown_platform_keyword};
use crate::{
    DataClass, Issue, IssueKind, IssueLocation, KEYWORD, Mark, PatternProblem, RedactError,
    escape_segment, is_mark_among_properties, join_pointer, parse_mark, pointer_segments,
};

type Node = Map<String, Value>;

/// The schemas of Rust types, see [`SchemaClassification::of`].
static RUST_TYPES: LazyLock<RwLock<HashMap<TypeId, Arc<SchemaClassification>>>> =
    LazyLock::new(RwLock::default);

/// The result of [`SchemaClassification::inspect`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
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
    /// Compiled `patternProperties`; `None` if Rust cannot compile the pattern, reads
    /// it differently than a JSON Schema does, or needs too much memory for it.
    patterns: HashMap<String, Result<Pattern, PatternProblem>>,
    /// Names in the schema that are misprints when they are used as a keyword.
    misprints: HashSet<String>,
    /// Names in the schema that are unknown keywords of the platform when they are
    /// used as a keyword.
    unknown_keywords: HashSet<String>,
    /// The ways from the whole schema to the embedded documents with their own
    /// `$id`. A `$ref` belongs to the innermost one around it.
    steps: Vec<Step>,
    /// For each node inside an embedded document, the index in `steps` of the last
    /// step to this document. A node keeps only this number: a copy of the
    /// location for every node needs the size of the schema multiplied by itself.
    bases: HashMap<usize, usize>,
    /// The strictest class in a node, in everything below it, and in what it refers
    /// to. Nodes without a class are missing. This and the next field are computed
    /// once: a schema can combine its nodes in more ways than anybody can visit.
    strictest: HashMap<usize, DataClass>,
    /// The same only for the parts of the value: its properties and elements.
    strictest_part: HashMap<usize, DataClass>,
    /// The nodes that do not allow other properties than the declared ones.
    closed: HashSet<usize>,
    /// The nodes that allow no value at all, because they use a `false`.
    never: HashSet<usize>,
}

/// One step of the way from the whole schema to an embedded document.
///
/// Two documents below the same name share the steps to this name. So a name of
/// the schema is kept once at most, and all steps together are never larger than
/// the schema. A location of its own for each document is larger: many documents
/// below one long name then need the length of the name for each of them.
#[derive(Debug, Clone)]
struct Step {
    /// The step before this one, if this is not the first one.
    parent: Option<usize>,
    key: Key,
}

/// The name of a property, or the index in a list.
#[derive(Debug, Clone)]
enum Key {
    Name(String),
    Index(usize),
}

/// A [`Key`] of the schema that is read now, and its step if it was kept.
type Passed<'a> = (PassedKey<'a>, Option<usize>);

#[derive(Clone, Copy)]
enum PassedKey<'a> {
    Name(&'a str),
    Index(usize),
}

/// How many fields [`SchemaClassification::inspect`] visits. A type has far fewer.
const MAX_INSPECTED_FIELDS: usize = 10_000;

/// The size of all paths together that [`SchemaClassification::redact`] returns
/// and that [`lint_schema`](crate::lint_schema) reports, and the size of
/// everything that [`SchemaClassification::inspect`] builds.
pub const MAX_SIZE_OF_PATHS: usize = 64 << 20;

/// What a path needs in a list of paths, apart from its text.
const SIZE_OF_PATH_ENTRY: usize = 2 * size_of::<String>();

/// How many `patternProperties` are compiled, and the size of each. A few characters
/// can describe a pattern that needs megabytes.
const MAX_PATTERNS: usize = 1_000;
const MAX_PATTERN_SIZE: usize = 64 << 10;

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
            unknown_keywords: HashSet::new(),
            steps: Vec::new(),
            bases: HashMap::new(),
            strictest: HashMap::new(),
            strictest_part: HashMap::new(),
            closed: HashSet::new(),
            never: HashSet::new(),
        };
        let mut nodes = Vec::new();
        classification.collect(&schema, &mut Vec::new(), None, &mut nodes);
        classification.collect_classes(&nodes);
        classification.collect_closed(&nodes);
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
    ///
    /// It stops after 10,000 fields, and before it needs more than 64 MiB for the
    /// paths and for what it keeps of each field. The second limit needs very
    /// long names, because a path contains all names above its field, or thousands
    /// of fields that each combine thousands of schemas. The result then has the issue
    /// [`IssueKind::TooManyFields`] with an empty location, its strictest class is
    /// `secret`, and its lists are not complete.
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
    /// `value` is the part of the instance at `root`.
    ///
    /// # Errors
    ///
    /// All of `value` is replaced in both cases, so it is safe to show it.
    ///
    /// - [`RedactError::RootNotFound`]: the schema does not declare `root`, so the
    ///   call is wrong. A root that is hidden as a whole is no error: the only
    ///   path is then empty.
    /// - [`RedactError::TooManyPaths`]: the paths would need more than 64 MiB. This
    ///   needs a document with very long keys, or with more than a million hidden
    ///   values.
    pub fn redact(
        &self,
        root: &str,
        value: &mut Value,
        visible: DataClass,
        mask: &Value,
    ) -> Result<Vec<String>, RedactError> {
        let Some(place) = self.locate(root) else {
            *value = mask.clone();
            return Err(RedactError::RootNotFound);
        };
        let mut redactor = Redactor::new(self, visible, mask, Mode::Document);
        redactor.visit(&place, value, &Location::Root);
        if redactor.has_too_many_paths {
            *value = mask.clone();
            return Err(RedactError::TooManyPaths);
        }
        let mut hidden = redactor.hidden;
        hidden.sort_unstable();
        hidden.dedup();
        Ok(hidden)
    }

    /// The same as [`redact`](Self::redact) for a whole value that has just been
    /// serialized from the Rust type of this schema.
    ///
    /// If such a value differs from its schema, the type keeps something out of the
    /// schema, for example with `#[schemars(skip)]`. Nobody could classify it, so
    /// it is hidden. In a stored document it can be a field of a newer version,
    /// which `redact` shows.
    pub(crate) fn redact_instance(&self, value: &mut Value, visible: DataClass, mask: &Value) {
        let mut redactor = Redactor::new(self, visible, mask, Mode::Instance);
        redactor.visit(&self.place([&*self.schema], None), value, &Location::Root);
    }

    /// The parts of the `default` of `field` that a reader may not see.
    pub(crate) fn hidden_in_default(&self, field: &Place<'_>, default: &Value) -> Vec<Value> {
        let mut redactor = Redactor::new(self, DataClass::Public, &Value::Null, Mode::Default);
        redactor.visit(field, &mut default.clone(), &Location::Root);
        if redactor.has_too_many_paths {
            // The paths were dropped, so nobody knows which parts are hidden.
            return vec![default.clone()];
        }
        let hidden = redactor.hidden.iter();
        hidden
            .filter_map(|path| default.pointer(path).cloned())
            .collect()
    }

    /// What `schema`, a node of this document, says about a field. Nothing around it
    /// counts.
    pub(crate) fn field<'a>(&'a self, schema: &'a Value) -> Place<'a> {
        self.place([schema], None)
    }

    /// The part of `field` that `schema` describes, together with everything else that
    /// the document says about this part. `schema` is in the `keyword` of one of the
    /// nodes of `field`, and `name` is its name or its index there.
    pub(crate) fn part<'a>(
        &'a self,
        field: &Place<'a>,
        keyword: &str,
        name: &str,
        schema: &'a Value,
    ) -> Place<'a> {
        let in_all_nodes = || field.nodes.iter().filter_map(|node| node.get(keyword));
        let mut schemas = match keyword {
            "properties" => self.property_schemas(field, name),
            "patternProperties" => in_all_nodes().filter_map(|map| map.get(name)).collect(),
            "additionalProperties" | "unevaluatedProperties" => in_all_nodes().collect(),
            "items" | "prefixItems" | "additionalItems" | "contains" | "unevaluatedItems" => {
                // Without an index, it describes the elements after the tuple.
                Self::element_schemas(field, name.parse().unwrap_or(usize::MAX))
            }
            _ => Vec::new(),
        };
        if !schemas.iter().any(|other| ptr::eq(*other, schema)) {
            schemas.push(schema);
        }
        // A part whose class is not known makes the field `secret`. This is right for a
        // document, but here it says nothing about the other parts.
        let around = if field.issues.is_empty() {
            field.class
        } else {
            let marks = field.nodes.iter().filter_map(|node| node.get(KEYWORD));
            let classes = marks.filter_map(|mark| match parse_mark(mark) {
                Ok(Mark::Class(class)) => Some(class),
                Ok(Mark::Opaque(_)) | Err(_) => None,
            });
            classes.max().max(field.around)
        };
        self.place(schemas, around)
    }

    /// The document, whose nodes the other methods refer to.
    pub(crate) fn schema(&self) -> &Value {
        &self.schema
    }

    /// The mistakes in the marks of `node`. The linter and the redactor both ask
    /// here, so they cannot disagree about what a valid mark is.
    pub(crate) fn mark_issues(&self, node: &Node) -> Vec<IssueKind> {
        let mut issues = Vec::new();
        if let Some(Err(found)) = node.get(KEYWORD).map(parse_mark) {
            issues.push(IssueKind::InvalidMark(found));
        }
        for keyword in malformed_keywords(node) {
            issues.push(IssueKind::MalformedKeyword(keyword.to_owned()));
        }
        if !self.misprints.is_empty() || !self.unknown_keywords.is_empty() {
            for keyword in node.keys() {
                if self.misprints.contains(keyword) {
                    issues.push(IssueKind::MisspelledKeyword(keyword.clone()));
                } else if self.unknown_keywords.contains(keyword) {
                    issues.push(IssueKind::UnknownKeyword(keyword.clone()));
                }
            }
        }
        if let Some(properties) = object(node, "properties") {
            let is_mark = |name: &str| properties.get(name).is_some_and(is_mark_among_properties);
            if self.misprints.is_empty() {
                if is_mark(KEYWORD) {
                    issues.push(IssueKind::MarkAmongProperties(KEYWORD.to_owned()));
                }
            } else {
                for name in properties.keys() {
                    if (name == KEYWORD || self.misprints.contains(name)) && is_mark(name) {
                        issues.push(IssueKind::MarkAmongProperties(name.clone()));
                    }
                }
            }
        }
        issues
    }

    /// The `patternProperties` of `node` whose class counts for every property,
    /// because the pattern cannot be used.
    pub(crate) fn unusable_patterns<'a>(
        &'a self,
        node: &'a Node,
    ) -> impl Iterator<Item = (&'a String, PatternProblem)> {
        object(node, "patternProperties")
            .into_iter()
            .flat_map(Map::keys)
            .filter_map(|pattern| match self.patterns.get(pattern) {
                Some(Err(problem)) => Some((pattern, *problem)),
                _ => None,
            })
    }

    /// Finds the names and all nodes of the document. `way` has the keys from the
    /// whole schema to `value`, and `base` is the last step to the innermost
    /// embedded document with an `$id` around `value`.
    fn collect<'a>(
        &mut self,
        value: &'a Value,
        way: &mut Vec<Passed<'a>>,
        mut base: Option<usize>,
        nodes: &mut Vec<&'a Node>,
    ) {
        match value {
            Value::Object(map) => {
                nodes.push(map);
                let has_id = map
                    .get("$id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.starts_with('#'));
                // The whole schema is no embedded document.
                if has_id && !way.is_empty() {
                    base = self.keep(way);
                }
                if let Some(base) = base {
                    self.bases.insert(address(map), base);
                }
                for pattern in object(map, "patternProperties")
                    .into_iter()
                    .flat_map(Map::keys)
                {
                    if !self.patterns.contains_key(pattern) {
                        let compiled = if self.patterns.len() < MAX_PATTERNS {
                            compile(pattern)
                        } else {
                            Err(PatternProblem::TooManyPatterns)
                        };
                        self.patterns.insert(pattern.clone(), compiled);
                    }
                }
                for (name, value) in map {
                    if is_misprint(name) {
                        self.misprints.insert(name.clone());
                    } else if is_unknown_platform_keyword(name) {
                        self.unknown_keywords.insert(name.clone());
                    }
                    way.push((PassedKey::Name(name), None));
                    self.collect(value, way, base, nodes);
                    way.pop();
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    way.push((PassedKey::Index(index), None));
                    self.collect(item, way, base, nodes);
                    way.pop();
                }
            }
            _ => {}
        }
    }

    /// Keeps the steps of `way` that are not kept yet. Returns the last step.
    fn keep(&mut self, way: &mut [Passed<'_>]) -> Option<usize> {
        let mut parent = None;
        for (key, step) in way {
            if step.is_none() {
                *step = Some(self.steps.len());
                self.steps.push(Step {
                    parent,
                    key: match *key {
                        PassedKey::Name(name) => Key::Name(name.to_owned()),
                        PassedKey::Index(index) => Key::Index(index),
                    },
                });
            }
            parent = *step;
        }
        parent
    }

    /// Computes `strictest` and `strictest_part`. The class of a node goes to every
    /// node that uses it, first `secret` and then `pii`.
    fn collect_classes(&mut self, nodes: &[&Node]) {
        let mut own = Vec::new();
        let mut users = Users::new();
        for node in nodes {
            let mut place = Place::default();
            self.read_marks(node, &mut place);
            let same_field = self.schemas_of_the_field(node, &mut place);
            for used in same_field
                .into_iter()
                .map(|(_, schema)| schema)
                .chain(schemas_of_the_parts(node))
                .chain(schemas_of_something_else(node))
            {
                match used {
                    Value::Object(used) => {
                        users.entry(address(used)).or_default().push(address(node));
                    }
                    Value::Bool(_) => {}
                    _ => place.class = Some(DataClass::Secret),
                }
            }
            own.push((address(node), place.strictest()));
        }
        for class in classes_that_hide() {
            let of_class = own.iter().filter(|(_, own)| *own == class);
            for node in with_users(of_class.map(|(node, _)| *node), &users) {
                self.strictest.entry(node).or_insert(class);
            }
        }
        for node in nodes {
            let parts = schemas_of_the_parts(node);
            if let Some(class) = parts.filter_map(|schema| self.strictest_in(schema)).max() {
                self.strictest_part.insert(address(node), class);
            }
        }
    }

    /// Computes `closed` and `never`. A node is also closed if it uses a closed one, or
    /// if all of its alternatives are closed.
    fn collect_closed(&mut self, nodes: &[&Node]) {
        let says = |node: &Node, keyword: &str, is_allowed: bool| {
            node.get(keyword)
                .is_some_and(|schema| is_false(schema) != is_allowed)
        };
        let mut always = Users::new();
        let mut any = Users::new();
        // The node, and how many of its alternatives are open: they allow something, and
        // later in this function, they are also not closed.
        let mut choices: Vec<(usize, usize)> = Vec::new();
        // The same as `any`, without the schemas that apply only to some values.
        let mut alternatives = Users::new();
        let mut never: Vec<usize> = Vec::new();
        for node in nodes {
            let owner = address(node);
            let mut choice_of = HashMap::new();
            for (relation, schema) in self.schemas_of_the_field(node, &mut Place::default()) {
                let choice = match relation {
                    Relation::Alternative(keyword) => {
                        Some(*choice_of.entry(keyword).or_insert_with(|| {
                            choices.push((owner, 0));
                            choices.len() - 1
                        }))
                    }
                    _ => None,
                };
                if is_false(schema) {
                    if matches!(relation, Relation::Always | Relation::Ref) {
                        never.push(owner);
                    }
                    continue;
                }
                if let Some(choice) = choice {
                    choices[choice].1 += 1;
                }
                let Value::Object(used) = schema else {
                    continue;
                };
                match (relation, choice) {
                    (_, Some(choice)) => {
                        alternatives.entry(address(used)).or_default().push(choice);
                    }
                    (Relation::Always | Relation::Ref, _) => {
                        always.entry(address(used)).or_default().push(owner);
                    }
                    // In doubt, the condition is true.
                    (Relation::Conditional, _) => {
                        any.entry(address(used)).or_default().push(choices.len());
                        choices.push((owner, 1));
                    }
                    // An `if` decides nothing about the field, and an alternative
                    // always has a choice.
                    (Relation::If | Relation::Alternative(_), None) => {}
                }
            }
        }
        // A choice between nothing but `false`.
        let no_choice = choices.iter().filter(|(_, open)| *open == 0);
        never.extend(no_choice.map(|(owner, _)| *owner));
        while let Some(node) = never.pop() {
            if self.never.insert(node) {
                never.extend(always.get(&node).into_iter().flatten());
                never.extend(close(&mut choices, alternatives.get(&node)));
            }
        }

        // `unevaluatedProperties` does not forbid what `additionalProperties` allows.
        let open = nodes.iter().filter(|node| {
            says(node, "additionalProperties", true) || says(node, "unevaluatedProperties", true)
        });
        let open = with_users(open.map(|node| address(node)), &always);

        let mut queue: Vec<usize> = nodes
            .iter()
            .filter(|node| {
                says(node, "additionalProperties", false)
                    || says(node, "unevaluatedProperties", false) && !open.contains(&address(node))
            })
            .map(|node| address(node))
            .collect();
        while let Some(node) = queue.pop() {
            if !self.closed.insert(node) {
                continue;
            }
            queue.extend(always.get(&node).into_iter().flatten());
            queue.extend(close(&mut choices, any.get(&node)));
            // Otherwise it does not count as open any more.
            if !self.never.contains(&node) {
                queue.extend(close(&mut choices, alternatives.get(&node)));
            }
        }
    }

    /// The strictest class anywhere in `schema`, if it is not `public`.
    fn strictest_in(&self, schema: &Value) -> Option<DataClass> {
        match schema {
            Value::Object(node) => self.strictest.get(&address(node)).copied(),
            Value::Bool(_) => None,
            _ => Some(DataClass::Secret),
        }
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
        let schemas: Vec<&Value> = schemas.into_iter().collect();
        // `public` around a field hides nothing, and it must not make a forgotten field
        // look classified.
        let around = around.filter(|class| *class > DataClass::Public);
        let mut place = Place {
            class: around,
            around,
            is_forbidden: !schemas.is_empty()
                && schemas.iter().all(|schema| match schema {
                    Value::Object(node) => self.never.contains(&address(node)),
                    _ => is_false(schema),
                }),
            is_closed: schemas
                .iter()
                .filter_map(|schema| schema.as_object())
                .any(|node| self.closed.contains(&address(node))),
            // All fields are listed, so that a new one cannot be forgotten here.
            nodes: Vec::new(),
            opaque_paths: Vec::new(),
            issues: Vec::new(),
            allows_anything: false,
            always_used_by: Users::new(),
        };
        // Several schemas can come from several alternatives.
        let mut queue: Vec<(&Value, bool)> = schemas.into_iter().map(|s| (s, true)).collect();
        let mut seen = HashSet::new();
        while let Some((schema, is_alternative)) = queue.pop() {
            place.allows_anything |= is_alternative && says_nothing(schema);
            let node = match schema {
                Value::Object(node) => node,
                Value::Bool(_) => continue,
                _ => {
                    place.add_issue(IssueKind::NotASchema(schema.to_string()));
                    continue;
                }
            };
            if !seen.insert(ptr::from_ref(node)) {
                continue;
            }
            self.read_marks(node, &mut place);
            for (relation, schema) in self.schemas_of_the_field(node, &mut place) {
                let is_alternative = match relation {
                    Relation::Ref => is_alternative,
                    Relation::Alternative(_) => true,
                    Relation::Always | Relation::If | Relation::Conditional => false,
                };
                queue.push((schema, is_alternative));
            }
            // They do not describe the value itself, so they are no `nodes`. A name or
            // an embedded text cannot be hidden without the whole value.
            let aside = schemas_of_something_else(node)
                .filter_map(|schema| self.strictest_in(schema))
                .max();
            place.class = place.class.max(aside);
            place.nodes.push(node);
        }
        if place.nodes.iter().any(|node| {
            node.contains_key("unevaluatedProperties") || node.contains_key("unevaluatedItems")
        }) {
            for node in &place.nodes {
                for (relation, schema) in self.schemas_of_the_field(node, &mut Place::default()) {
                    if let (Relation::Ref | Relation::Always, Value::Object(used)) =
                        (relation, schema)
                    {
                        let users = place.always_used_by.entry(address(used)).or_default();
                        users.push(address(node));
                    }
                }
            }
        }
        place
    }

    /// The schemas that `node` applies to the same field.
    fn schemas_of_the_field<'a>(
        &'a self,
        node: &'a Node,
        place: &mut Place<'_>,
    ) -> Vec<(Relation, &'a Value)> {
        let mut schemas = Vec::new();
        if let Some(target) = node.get("$ref") {
            if let Some(schema) = target.as_str().and_then(|target| self.follow(node, target)) {
                schemas.push((Relation::Ref, schema));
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
        for (keyword, relation) in [
            ("allOf", Relation::Always),
            ("anyOf", Relation::Alternative("anyOf")),
            ("oneOf", Relation::Alternative("oneOf")),
        ] {
            let branches = node.get(keyword).and_then(Value::as_array);
            schemas.extend(branches.into_iter().flatten().map(|s| (relation, s)));
        }
        for (keyword, relation) in [
            ("if", Relation::If),
            ("then", Relation::Conditional),
            ("else", Relation::Conditional),
        ] {
            schemas.extend(node.get(keyword).map(|schema| (relation, schema)));
        }
        for keyword in ["dependencies", "dependentSchemas"] {
            let dependent = object(node, keyword).into_iter().flat_map(Map::values);
            // A list has names of properties.
            let dependent = dependent.filter(|schema| !schema.is_array());
            schemas.extend(dependent.map(|schema| (Relation::Conditional, schema)));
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
        self.document_of(node)?
            .pointer(&pointer)
            .filter(|schema| schema.is_object() || schema.is_boolean())
    }

    /// The document that a `$ref` of `node` belongs to: the innermost embedded
    /// document with an `$id` around it, or the whole schema.
    fn document_of(&self, node: &Node) -> Option<&Value> {
        // From the document back to the whole schema.
        let mut keys = Vec::new();
        let mut next = self.bases.get(&address(node)).copied();
        while let Some(index) = next {
            let step = self.steps.get(index)?;
            keys.push(&step.key);
            next = step.parent;
        }
        let mut document = &*self.schema;
        for key in keys.iter().rev() {
            document = match key {
                Key::Name(name) => document.as_object()?.get(name)?,
                Key::Index(index) => document.as_array()?.get(*index)?,
            };
        }
        Some(document)
    }

    /// Whether `name` matches `pattern`. `None` if this is not certain, because Rust
    /// cannot compile the pattern, or reads it differently than a JSON Schema does.
    fn matches(&self, pattern: &str, name: &str) -> Option<bool> {
        let pattern = self.patterns.get(pattern)?.as_ref().ok()?;
        // Only in Rust, `\w` and the like can know more than ASCII ...
        let depends_on_unicode = pattern.has_classes && !name.is_ascii();
        // ... and `.` matches these.
        let has_line_end = pattern.has_dot && name.contains(['\r', '\u{2028}', '\u{2029}']);
        (!depends_on_unicode && !has_line_end).then(|| pattern.regex.is_match(name))
    }

    fn read_marks(&self, node: &Node, place: &mut Place<'_>) {
        match node.get(KEYWORD).map(parse_mark) {
            Some(Ok(Mark::Class(class))) => place.class = place.class.max(Some(class)),
            Some(Ok(Mark::Opaque(paths))) => place.opaque_paths.extend(
                paths
                    .into_iter()
                    .map(|path| pointer_segments(path).collect::<Vec<_>>()),
            ),
            // `mark_issues` reports a mark that cannot be read.
            None | Some(Err(_)) => {}
        }
        for issue in self.mark_issues(node) {
            place.add_issue(issue);
        }
    }

    fn property_schemas<'a>(&self, place: &Place<'a>, name: &str) -> Vec<&'a Value> {
        let mut schemas = Vec::new();
        let evaluated =
            place.nodes_that_cover("unevaluatedProperties", |n| self.declares_property(n, name));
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
                schemas.extend(node.get("additionalProperties").filter(|s| !s.is_boolean()));
            }
            if !evaluated.contains(&address(node)) {
                schemas.extend(
                    node.get("unevaluatedProperties")
                        .filter(|s| !s.is_boolean()),
                );
            }
        }
        schemas
    }

    /// The schemas of the list element at `index`.
    fn element_schemas<'a>(place: &Place<'a>, index: usize) -> Vec<&'a Value> {
        let mut schemas = Vec::new();
        let evaluated = place.nodes_that_cover("unevaluatedItems", |node| {
            let (tuple, rest) = tuple_and_rest(node);
            rest.is_some() || tuple.is_some_and(|tuple| index < tuple.len())
        });
        for node in &place.nodes {
            let (tuple, rest) = tuple_and_rest(node);
            schemas.extend(tuple.and_then(|tuple| tuple.get(index)).or(rest));
            schemas.extend(node.get("contains").filter(|schema| !is_false(schema)));
            if !evaluated.contains(&address(node)) {
                let rest = node.get("unevaluatedItems");
                schemas.extend(rest.filter(|schema| **schema != Value::Bool(true)));
            }
        }
        schemas
    }

    /// Whether a schema allows `name` and says nothing about its value.
    fn allows_any_value(place: &Place<'_>, name: &str) -> bool {
        place.nodes.iter().any(|node| {
            node.get("additionalProperties") == Some(&Value::Bool(true))
                && !object(node, "properties").is_some_and(|p| p.contains_key(name))
        })
    }

    fn declares_property(&self, node: &Node, name: &str) -> bool {
        node.contains_key("additionalProperties")
            || object(node, "properties").is_some_and(|p| p.contains_key(name))
            || object(node, "patternProperties")
                .into_iter()
                .flat_map(Map::keys)
                .any(|pattern| self.matches(pattern, name) == Some(true))
    }
}

/// How a node applies a schema to the same field.
#[derive(Clone, Copy)]
enum Relation {
    Ref,
    /// In an `allOf`.
    Always,
    /// In the `anyOf` or the `oneOf`.
    Alternative(&'static str),
    If,
    /// Only for some values.
    Conditional,
}

/// The classes that hide a value, the strictest first. A new class does not compile
/// here until it is added.
const fn classes_that_hide() -> [DataClass; 2] {
    match DataClass::Public {
        DataClass::Public | DataClass::Pii | DataClass::Secret => {}
    }
    [DataClass::Secret, DataClass::Pii]
}

/// The nodes that use a node, by address.
type Users = HashMap<usize, Vec<usize>>;

/// Counts one alternative less as open in each of `closing`, and returns the nodes
/// that have no open alternative any more.
fn close(choices: &mut [(usize, usize)], closing: Option<&Vec<usize>>) -> Vec<usize> {
    let mut without_choice = Vec::new();
    for choice in closing.into_iter().flatten() {
        let (owner, open) = &mut choices[*choice];
        *open -= 1;
        if *open == 0 {
            without_choice.push(*owner);
        }
    }
    without_choice
}

/// `nodes`, everything that uses them, everything that uses that, and so on.
fn with_users(nodes: impl Iterator<Item = usize>, users: &Users) -> HashSet<usize> {
    let mut queue: Vec<usize> = nodes.collect();
    let mut found = HashSet::new();
    while let Some(node) = queue.pop() {
        if found.insert(node) {
            queue.extend(users.get(&node).into_iter().flatten());
        }
    }
    found
}

/// One of the `patternProperties`, and what decides whether Rust reads it for a
/// name as a JSON Schema does. This depends only on the pattern, so it is found once.
#[derive(Debug, Clone)]
struct Pattern {
    regex: Regex,
    /// It has `\w`, `\d`, `\s` or `\b`, which know more than ASCII only in Rust.
    has_classes: bool,
    /// It has a `.`, which matches other line ends in Rust.
    has_dot: bool,
}

/// Without Unicode, `\w` means the same as in a JSON Schema and needs little memory.
/// Rust refuses this for some patterns, such as `[^a]`. An error if Rust cannot
/// compile the pattern, or reads it differently than a JSON Schema does.
fn compile(pattern: &str) -> Result<Pattern, PatternProblem> {
    if has_rust_syntax(pattern) {
        return Err(PatternProblem::ReadDifferently);
    }
    let regex = [false, true]
        .into_iter()
        .find_map(|unicode| {
            RegexBuilder::new(pattern)
                .unicode(unicode)
                .size_limit(MAX_PATTERN_SIZE)
                .dfa_size_limit(MAX_PATTERN_SIZE)
                .build()
                .ok()
        })
        .ok_or(PatternProblem::NotCompiled)?;
    let lowercase = pattern.to_ascii_lowercase();
    Ok(Pattern {
        regex,
        has_classes: ["\\w", "\\d", "\\s", "\\b"]
            .iter()
            .any(|class| lowercase.contains(class)),
        has_dot: pattern.contains('.'),
    })
}

/// Whether Rust can read `pattern` differently than a JSON Schema does.
fn has_rust_syntax(pattern: &str) -> bool {
    // Set operations, classes such as `[[:alpha:]]`, and the start of a class.
    if ["&&", "--", "~~", "[]", "[^]", "{,", "\\b{"]
        .iter()
        .any(|syntax| pattern.contains(syntax))
    {
        return true;
    }
    let mut is_in_class = false;
    let mut chars = pattern.chars().peekable();
    while let Some(char) = chars.next() {
        match char {
            '\\' => {
                let has_other_meaning = chars.next().is_none_or(|escaped| {
                    matches!(escaped, '<' | '>')
                        || escaped.is_ascii_alphanumeric() && !"dDwWsSbBtnrfvxupP".contains(escaped)
                });
                if has_other_meaning {
                    return true;
                }
            }
            '[' if is_in_class => return true,
            '[' => is_in_class = true,
            ']' => is_in_class = false,
            // Flags such as `(?i)`
            '(' if !is_in_class
                && chars.next_if_eq(&'?').is_some()
                && chars.peek() != Some(&':') =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// The keywords whose value must be a list or an object, and is not.
pub fn malformed_keywords(node: &Node) -> impl Iterator<Item = &'static str> {
    let lists = ["allOf", "anyOf", "oneOf", "prefixItems"]
        .into_iter()
        .filter(|keyword| node.get(*keyword).is_some_and(|value| !value.is_array()));
    let maps = [
        "properties",
        "patternProperties",
        "dependencies",
        "dependentSchemas",
    ]
    .into_iter()
    .filter(|keyword| node.get(*keyword).is_some_and(|value| !value.is_object()));
    lists.chain(maps)
}

/// Whether `schema` allows every value.
fn says_nothing(schema: &Value) -> bool {
    match schema {
        Value::Bool(is_allowed) => *is_allowed,
        Value::Object(node) => node.keys().all(|keyword| {
            matches!(
                keyword.as_str(),
                "$schema"
                    | "$comment"
                    | "title"
                    | "description"
                    | "default"
                    | "examples"
                    | "deprecated"
                    | "readOnly"
                    | "writeOnly"
                    | KEYWORD
            )
        }),
        _ => false,
    }
}

/// Whether two values are equal. JSON has one kind of numbers, so `1` is `1.0`.
fn is_equal(a: &Value, b: &Value) -> bool {
    a == b || a.is_number() && b.is_number() && a.as_f64() == b.as_f64()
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

/// Whether `value` has one of the JSON types in the value of `type`.
fn is_of_a_type(value: &Value, types: &Value) -> bool {
    match types {
        Value::Array(types) => types.iter().any(|name| is_of_type(value, name)),
        name => is_of_type(value, name),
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
pub struct Place<'a> {
    nodes: Vec<&'a Node>,
    /// The strictest class of the field and of everything around it.
    class: Option<DataClass>,
    /// The class of the object or the list that contains the field.
    around: Option<DataClass>,
    /// The segments of each path to a personal part.
    opaque_paths: Vec<Vec<String>>,
    issues: Vec<IssueKind>,
    /// The schema of the field is `false`.
    is_forbidden: bool,
    /// The schema does not allow other properties than the declared ones.
    is_closed: bool,
    /// One of the alternatives, such as `true`, allows every value.
    allows_anything: bool,
    /// For the `unevaluated…` keywords: the nodes that always apply a node.
    always_used_by: Users,
}

impl Place<'_> {
    /// The nodes with a `keyword` that does not apply, because `covers` is true for
    /// the node or for one that always applies together with it. A branch that applies
    /// only to some values does not count, so in doubt the class of `keyword` is used.
    fn nodes_that_cover(&self, keyword: &str, covers: impl Fn(&Node) -> bool) -> HashSet<usize> {
        if !self.nodes.iter().any(|node| node.contains_key(keyword)) {
            return HashSet::new();
        }
        let covering = self.nodes.iter().filter(|node| covers(node));
        with_users(covering.map(|node| address(node)), &self.always_used_by)
    }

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

    /// Whether the schema describes an object and does not say that there can be
    /// more properties than the declared ones.
    fn lists_all_properties(&self) -> bool {
        self.expects(&Value::Object(Map::new())) && !self.is_open()
    }

    /// Whether one of the alternatives allows more properties than the declared ones.
    fn is_open(&self) -> bool {
        self.nodes.iter().any(|node| {
            ["additionalProperties", "unevaluatedProperties"]
                .iter()
                .any(|keyword| node.get(*keyword).is_some_and(|schema| !is_false(schema)))
        })
    }

    /// Whether a node says that the field can have a value of this JSON type. A
    /// node that says nothing about the type, such as `{}`, does not count.
    fn expects(&self, value: &Value) -> bool {
        self.nodes.iter().any(|node| {
            if let Some(types) = node.get("type") {
                return is_of_a_type(value, types);
            }
            node.get("const").is_some_and(|only| is_equal(only, value))
                || node
                    .get("enum")
                    .and_then(Value::as_array)
                    .is_some_and(|values| values.iter().any(|listed| is_equal(listed, value)))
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
                || node
                    .get("type")
                    .is_some_and(|names| is_of_a_type(value, names))
        });
        let is_listed = |node: &Node| {
            let mut values = node
                .get("enum")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .chain(node.get("const"));
            !(node.contains_key("const") || node.contains_key("enum"))
                || values.any(|listed| is_equal(listed, value))
        };
        lists.clone().next().is_some() && !lists.any(|node| is_listed(node))
    }

    /// How much memory the field keeps, in bytes, apart from the schema itself.
    /// It has a reference to each of its nodes, and a copy of their issues and of
    /// their paths to personal parts. So many fields with the same nodes need
    /// the size of these nodes for each field.
    fn size(&self) -> usize {
        let nodes = self.nodes.capacity().saturating_mul(size_of::<&Node>());
        let segments = self.opaque_paths.iter().flatten();
        let paths = segments
            .map(|segment| size_of::<String>().saturating_add(segment.len()))
            .fold(0, usize::saturating_add);
        let issues = self
            .issues
            .iter()
            .map(IssueKind::size)
            .fold(0, usize::saturating_add);
        let users = self
            .always_used_by
            .values()
            .map(|users| users.capacity().saturating_add(1))
            .fold(0, usize::saturating_add)
            .saturating_mul(size_of::<usize>());
        nodes
            .saturating_add(paths)
            .saturating_add(issues)
            .saturating_add(users)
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
    /// The size of everything that was built: the locations, the fields in the
    /// queue, and the copies for the result. A few fields below a long name need
    /// the length of the name for each of them, and a few fields with the same
    /// thousands of nodes need a list of these nodes for each of them.
    size: usize,
    result: Inspection,
}

impl<'a> Inspector<'a> {
    fn new(classification: &'a SchemaClassification) -> Self {
        Self {
            classification,
            seen: HashSet::new(),
            size: 0,
            result: Inspection::default(),
        }
    }

    fn report(&mut self, location: &str, kind: IssueKind) {
        self.result.issues.push(Issue {
            location: IssueLocation::Field(location.to_owned()),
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
            let children = self.visit(&place, &location);
            let fits = children.is_some();
            queue.extend(children.into_iter().flatten().rev());
            // Every place in the queue is visited later, so it counts already. A
            // schema with many properties in each object fills the queue fast.
            if !fits || visited + queue.len() > MAX_INSPECTED_FIELDS {
                self.report("", IssueKind::TooManyFields);
                self.result.strictest = DataClass::Secret;
                return;
            }
        }
    }

    /// Counts `size` bytes that the inspection builds next. Returns `false` if
    /// everything together is then too large. It is never counted down: what was
    /// built also took time.
    fn fits(&mut self, size: usize) -> bool {
        self.size = self.size.saturating_add(size);
        self.size <= MAX_SIZE_OF_PATHS
    }

    /// Returns the children, if they were not visited before. `None` if the
    /// inspection gets too large.
    fn visit(&mut self, place: &Place<'a>, location: &str) -> Option<Vec<(Place<'a>, String)>> {
        // The result gets a copy of each issue, and a copy of the location for each
        // issue and for a field without a class.
        let copies = place.issues.len() + usize::from(place.is_unclassified());
        let issues = place.issues.iter().map(IssueKind::size);
        let size = issues.fold(location.len().saturating_mul(copies), usize::saturating_add);
        if !self.fits(size) {
            return None;
        }
        for issue in &place.issues {
            self.report(location, issue.clone());
        }
        self.result.strictest = self.result.strictest.max(place.strictest());
        if place.is_unclassified() {
            self.result.unclassified.push(location.to_owned());
        }

        let mut nodes: Vec<_> = place.nodes.iter().map(|n| ptr::from_ref(*n)).collect();
        nodes.sort_unstable();
        let size = nodes.len().saturating_mul(size_of::<*const Node>());
        let visited = (nodes, place.class);
        // A field without nodes has nothing below it.
        if visited.0.is_empty() || self.seen.contains(&visited) {
            return Some(Vec::new());
        }
        // The list of nodes is kept until the end.
        if !self.fits(size) {
            return None;
        }
        self.seen.insert(visited);
        self.children(place, location)
    }

    /// `None` if the children are too large. For their locations, this is checked
    /// before they are built: each of them starts with a copy of `location`. A
    /// child itself is counted when it is built, and no other child is built
    /// after one that does not fit.
    fn children(&mut self, place: &Place<'a>, location: &str) -> Option<Vec<(Place<'a>, String)>> {
        let classification = self.classification;
        let names: BTreeSet<&String> = place
            .nodes
            .iter()
            .filter_map(|node| object(node, "properties"))
            .flatten()
            // It is no field, and it is reported at the object.
            .filter(|(name, schema)| !is_misplaced_mark(name, schema))
            .map(|(name, _)| name)
            .collect();
        let tuple_len = place
            .nodes
            .iter()
            .flat_map(|node| [node.get("items"), node.get("prefixItems")])
            .filter_map(|items| items.and_then(Value::as_array).map(Vec::len))
            .max()
            .unwrap_or(0);

        // One location for each name and each element, and two with a `*`. An
        // index has at most 20 digits.
        let count = names.len().saturating_add(tuple_len).saturating_add(2);
        let size_of_names: usize = names.iter().map(|name| name.len()).sum();
        let size = count
            .saturating_mul(location.len().saturating_add(21))
            .saturating_add(size_of_names);
        if !self.fits(size) {
            return None;
        }

        let mut children = Vec::new();
        let mut add = |inspector: &mut Self, schemas: Vec<&'a Value>, location: String| {
            // `false` allows no value, so there is nothing to classify.
            if schemas.iter().all(|schema| is_false(schema)) {
                return true;
            }
            let child = classification.place(schemas, place.class);
            let fits = children.len() < MAX_INSPECTED_FIELDS && inspector.fits(child.size());
            children.push((child, location));
            fits
        };
        for name in names {
            let schemas = classification.property_schemas(place, name);
            if !add(self, schemas, join_pointer(location, name)) {
                return None;
            }
        }

        let any_name = place.nodes.iter().flat_map(|node| {
            object(node, "patternProperties")
                .into_iter()
                .flat_map(Map::values)
                .chain(
                    ["additionalProperties", "unevaluatedProperties"]
                        .iter()
                        .filter_map(|keyword| node.get(*keyword))
                        .filter(|schema| !schema.is_boolean()),
                )
        });
        if !add(self, any_name.collect(), join_pointer(location, "*")) {
            return None;
        }

        for index in 0..tuple_len {
            let schemas = SchemaClassification::element_schemas(place, index);
            if !add(self, schemas, join_pointer(location, &index.to_string())) {
                return None;
            }
        }
        let schemas = SchemaClassification::element_schemas(place, tuple_len);
        add(self, schemas, join_pointer(location, "*")).then_some(children)
    }
}

/// What is redacted, because the rules differ a little.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Any JSON document.
    Document,
    /// A value that was just written by the type of the schema, so a difference
    /// between them means that the type hides something from the schema.
    Instance,
    /// The `default` in a schema. A part whose class is not known does not count: the
    /// mistake is reported, or it is a `$ref` that is not resolved yet.
    Default,
}

/// Where a value is, or where a node of a schema is. The path is only built when
/// it is needed, for a value that is hidden or for an issue: the names can be
/// long, and a path for every value copies them for each one.
pub enum Location<'a> {
    /// The whole value, or the whole schema.
    Root,
    /// The property with this name in the object at the first location.
    Name(&'a Location<'a>, &'a str),
    /// The element with this index in the list at the first location.
    Index(&'a Location<'a>, usize),
}

impl Location<'_> {
    /// The location as a JSON Pointer.
    pub fn to_pointer(&self) -> String {
        let mut segments = Vec::new();
        let mut location = self;
        loop {
            location = match location {
                Location::Root => break,
                Location::Name(parent, name) => {
                    segments.push(escape_segment(name));
                    parent
                }
                Location::Index(parent, index) => {
                    segments.push(index.to_string());
                    parent
                }
            };
        }
        let mut pointer = String::new();
        for segment in segments.iter().rev() {
            pointer.push('/');
            pointer.push_str(segment);
        }
        pointer
    }
}

struct Redactor<'a> {
    classification: &'a SchemaClassification,
    visible: DataClass,
    mask: &'a Value,
    mode: Mode,
    /// The paths of the hidden values, in the order of the visit. Empty for an
    /// instance, which does not need them.
    hidden: Vec<String>,
    /// What `hidden` needs: the texts, and the room of the list for each of them.
    size_of_paths: usize,
    has_too_many_paths: bool,
    /// The values, by address, where the rest of an opaque path, by its address, was
    /// used.
    tried: HashSet<(usize, usize)>,
}

impl<'a> Redactor<'a> {
    fn new(
        classification: &'a SchemaClassification,
        visible: DataClass,
        mask: &'a Value,
        mode: Mode,
    ) -> Self {
        Self {
            classification,
            visible,
            mask,
            mode,
            hidden: Vec::new(),
            size_of_paths: 0,
            has_too_many_paths: false,
            tried: HashSet::new(),
        }
    }

    fn hide(&mut self, value: &mut Value, location: &Location<'_>) {
        *value = self.mask.clone();
        if self.mode == Mode::Instance || self.has_too_many_paths {
            return;
        }
        let path = location.to_pointer();
        // A list has room for up to twice its entries. A short path needs less
        // than this room, so the text alone says little about millions of them.
        let size = SIZE_OF_PATH_ENTRY.saturating_add(path.len());
        self.size_of_paths = self.size_of_paths.saturating_add(size);
        if self.size_of_paths > MAX_SIZE_OF_PATHS {
            self.has_too_many_paths = true;
            self.hidden = Vec::new();
        } else {
            self.hidden.push(path);
        }
    }

    fn visit(&mut self, place: &Place<'a>, value: &mut Value, location: &Location<'_>) {
        // The whole value is hidden in the end, so the rest of it is not read.
        if self.has_too_many_paths {
            return;
        }
        if self.mode == Mode::Default && !place.issues.is_empty() {
            return;
        }
        if place.class > Some(self.visible)
            || place.is_forbidden && self.visible < DataClass::Secret
        {
            self.hide(value, location);
            return;
        }
        // The class of a part cannot be applied to a value of another type, and
        // the part can be anywhere in it.
        if !value.is_null() && !place.expects(value) && self.strictest_part(place) > self.visible {
            self.hide(value, location);
            return;
        }
        let is_instance = self.mode == Mode::Instance && self.visible < DataClass::Secret;
        if is_instance
            && !place.allows_anything
            && (self.differs_from_schema(place, value) || self.is_unknown_variant(place, value))
        {
            self.hide(value, location);
            return;
        }
        match value {
            Value::Object(map) => {
                // Nobody knows the class of such a property, so it can be a secret.
                let hides_undeclared = if is_instance {
                    !place.allows_anything
                        && !place.is_open()
                        && (place.is_closed || place.lists_all_properties())
                } else {
                    place.is_closed && self.visible < DataClass::Secret
                };
                for (name, value) in map.iter_mut() {
                    let location = Location::Name(location, name);
                    // The schemas of one property at a time. A list of them for every
                    // property of the object needs the number of the properties
                    // multiplied by the number of the nodes.
                    let schemas = self.classification.property_schemas(place, name);
                    if hides_undeclared && schemas.is_empty() {
                        self.hide(value, &location);
                        continue;
                    }
                    let mut child = self.classification.place(schemas, place.class);
                    child.allows_anything |= SchemaClassification::allows_any_value(place, name);
                    self.visit(&child, value, &location);
                }
            }
            Value::Array(elements) => {
                // After the tuples, every element has the same schemas, and a list
                // can be long.
                let tuples = place.nodes.iter().filter_map(|node| tuple_and_rest(node).0);
                let longest_tuple = tuples.map(Vec::len).max().unwrap_or(0);
                let classification = self.classification;
                let place_of = |index| {
                    let schemas = SchemaClassification::element_schemas(place, index);
                    classification.place(schemas, place.class)
                };
                let mut rest = None;
                for (index, value) in elements.iter_mut().enumerate() {
                    let location = Location::Index(location, index);
                    if index < longest_tuple {
                        self.visit(&place_of(index), value, &location);
                    } else {
                        self.visit(
                            rest.get_or_insert_with(|| place_of(index)),
                            value,
                            &location,
                        );
                    }
                }
            }
            _ => {}
        }
        if self.visible < DataClass::Pii {
            for segments in &place.opaque_paths {
                self.tried.clear();
                self.hide_path(value, segments, location);
            }
        }
    }

    /// Whether `value` is a variant of an enum that is not in the schema: a property
    /// has a fixed value in all variants, and this one has another value.
    fn is_unknown_variant(&self, place: &Place<'a>, value: &Value) -> bool {
        value.as_object().is_some_and(|map| {
            map.iter().any(|(name, value)| {
                if SchemaClassification::allows_any_value(place, name) {
                    return false;
                }
                let is_other = |tag| !is_equal(tag, value);
                // For one property at a time, as in `visit`.
                let schemas = self.classification.property_schemas(place, name);
                !schemas.is_empty()
                    && schemas
                        .iter()
                        .all(|schema| schema.get("const").is_some_and(is_other))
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
                // Another alternative is a list of any length.
                let has_list = place.nodes.iter().any(|node| {
                    node.get("type")
                        .is_some_and(|names| is_of_a_type(value, names))
                        && tuple_length(node).is_none()
                });
                lengths.peek().is_some()
                    && (!has_list && lengths.clone().all(|length| length != elements.len())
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
    fn hide_path(&mut self, value: &mut Value, segments: &[String], location: &Location<'_>) {
        // It is hidden already, or it says no more than the mask.
        if value == self.mask {
            return;
        }
        let Some((name, rest)) = segments.split_first() else {
            self.hide(value, location);
            return;
        };
        let address_of_value = ptr::from_ref::<Value>(value).addr();
        match value {
            Value::Null => {}
            Value::Object(map) => {
                if let Some(value) = map.get_mut(name) {
                    self.hide_path(value, rest, &Location::Name(location, name));
                } else if list_index(name).is_some() && !map.is_empty() {
                    // The path expects a list.
                    self.hide(value, location);
                }
            }
            Value::Array(elements) => {
                let selected = list_index(name);
                // Below, an index can lead to the same place in several ways.
                let rest_of_path = segments.as_ptr().addr();
                if selected.is_some() && !self.tried.insert((address_of_value, rest_of_path)) {
                    return;
                }
                for (index, value) in elements.iter_mut().enumerate() {
                    let location = Location::Index(location, index);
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "schema_tests.rs"]
mod schema_tests;
