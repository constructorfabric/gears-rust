# Feature: Planner


<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Read the Profile](#read-the-profile)
  - [Show the Profile to the Model](#show-the-profile-to-the-model)
  - [Plan Tools](#plan-tools)
  - [Build the Plan](#build-the-plan)
  - [Run the Agent Loop](#run-the-agent-loop)
  - [Build the Prompt](#build-the-prompt)
  - [Queue a Received Record](#queue-a-received-record)
  - [Process a Record](#process-a-record)
  - [Manage What a Subject Told an Agent](#manage-what-a-subject-told-an-agent)
  - [Score the Planner](#score-the-planner)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Numbered Profile](#numbered-profile)
  - [Plan Tools](#plan-tools-1)
  - [Plan Building](#plan-building)
  - [Agent Loop](#agent-loop)
  - [Prompt](#prompt)
  - [Record Queue](#record-queue)
  - [Processing](#processing)
  - [Managing Facts](#managing-facts)
  - [Manage-Facts Route](#manage-facts-route)
  - [Reference Evaluation Set](#reference-evaluation-set)
- [6. Acceptance Criteria](#6-acceptance-criteria)
- [7. Non-Functional Considerations](#7-non-functional-considerations)

<!-- /toc -->

- [ ] `p1` - **ID**: `cpt-cf-construct-featstatus-planner-implemented`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p1` - `cpt-cf-construct-feature-planner`

## 1. Feature Context

### 1.1 Overview

The planner decides how a record changes the subject's profile. A language model proposes add, replace and remove
steps through tools; the planner builds them into a plan in memory and writes nothing. This document covers the profile
read port, the numbered profile the model sees, the plan tools with their checks, building the plan with its node keys
and origin, the agent loop with its caps and drop events, the prompt, the queue that takes a received record from
intake, the processing of a record through the checks, Admission and the writer with a rerun on a write conflict, and
the reference evaluation set that scores the planner.

### 1.2 Purpose

Construct keeps one consistent profile per subject and avoids contradicting facts (`cpt-cf-construct-fr-fact-decisions`).
The model works on numbered lines and plain kind names, never on IDs
(`cpt-cf-construct-principle-model-never-sees-ids`). The tools refuse a call that breaks a rule and tell the model
why, so the plan holds only steps that fit the profile schema.

**Out of scope**: skipping a fact under an open review request (Review Queue); the graph storage implementations of the
profile read and the write (Profile Writer); the context processing runs under for a tenant; wiring the queue into the
gear in place of the stub that drops every record, which waits for those three and for the admission rules from the
deployment configuration.

**Requirements**: `cpt-cf-construct-fr-fact-decisions`

**Principles**: `cpt-cf-construct-principle-model-never-sees-ids`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-construct-actor-llm-gateway` | The model behind the model client. It sees the numbered profile and calls the plan tools. |
| `cpt-cf-construct-actor-graph-storage` | Holds the profile the planner reads. |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md)
- **Design**: [DESIGN.md](../DESIGN.md), component `cpt-cf-construct-component-planner`, entities Plan and Profile
- **Decomposition**: [DECOMPOSITION.md](../DECOMPOSITION.md), entry 2.5
- **Dependencies**: `cpt-cf-construct-feature-model-client`; the person types and their cardinality in
  [profile-writer.md](profile-writer.md)

## 2. Actor Flows (CDSL)

**Use cases**: None in this part. The planner is internal; the flow from a received record comes with the hand-off.

## 3. Processes / Business Logic (CDSL)

### Read the Profile

- [ ] `p1` - **ID**: `cpt-cf-construct-algo-planner-read-profile`

1. [ ] - `p1` - The planner works on the subject's current profile and its version, read from graph storage through
   the `ProfileSource` port, not through the Profile Reader or the writer. The graph storage implementation of the
   port comes with the Profile Writer - `inst-read-source`
2. [ ] - `p1` - Each fact comes with its node key, its category, its property and its value. The version is the root
   node's version, which the planner carries as an opaque value into the plan - `inst-read-facts`

### Show the Profile to the Model

- [ ] `p1` - **ID**: `cpt-cf-construct-algo-planner-numbered-profile`

1. [ ] - `p1` - Each node is one line: `n. kind: {fields}`, or `n. kind (owned by m): {fields}` for an entry owned by
   node `m`; each link is one line after the nodes: `n. link kind from a to b: {fields}`. Lines are numbered from 1 in
   the order of the read, nodes first. A node this plan adds takes the next number when the tool answers -
   `inst-number-lines`
2. [ ] - `p1` - Every value is shown as compact JSON, a text value as a JSON string, so a line break in a value cannot
   start a line that looks like another value - `inst-number-values`
3. [ ] - `p1` - The model never sees a node key, a tenant or subject id, a type id or the fact's origin - `inst-number-no-ids`

### Plan Tools

- [ ] `p1` - **ID**: `cpt-cf-construct-algo-planner-tools`

1. [ ] - `p1` - Four tools: `add(kind, value, owner, confidence)`, `link(kind, from, to, fields, confidence)`,
   `replace(number, value, confidence)` and `remove(number, confidence)`. They only add steps to the plan in memory -
   `inst-tools-set`
2. [ ] - `p1` - `add` offers every node kind of the schema by name, `link` every link kind. The kind decides the
   category. A kind owned by a node needs `owner`, the number of a node of a kind that may own it, and a kind the root
   owns takes none - `inst-tools-properties`
3. [ ] - `p1` - A value is checked against its property's schema in the person type. A refusal names the broken rule
   and where it is broken, and the schema the property takes. It does not repeat the value. A refusal repeats at most
   80 characters of a tool or property name or of a parse error - `inst-tools-value`
4. [ ] - `p1` - A number must name a value of the profile, and only one step may use it - `inst-tools-number`
5. [ ] - `p1` - The profile holds one `me`: a second is refused with the number of the one held, to replace -
   `inst-tools-cardinality`
6. [ ] - `p1` - A node already held is refused with its number: an `add` or a `replace` to a name (the kind's key
   property: `name`, `text`, `label` or `id`) another node of the same kind and owner holds, or that the plan already
   adds, and a `replace` with exactly the value the node already has. Text is compared without case and spacing. The
   model links to the number it is given. A node the person forgot from the message being planned is refused too;
   for a fact candidate or a screen text, a node the person forgot from any connector's message. Only the newest
   marks are kept, and a node learned from an agent or a review leaves none - `inst-tools-duplicate`
7. [ ] - `p1` - `replace` takes the complete new value: fields left out of an object are gone. The node keeps its key,
   its links and what it owns. `remove` of a node takes the nodes it owns with it, and its links go with them; `remove`
   of a link number removes the link. A link is refused for a link kind the two kinds do not fit, for a node a step
   removes, and for a link the profile or the plan already holds - `inst-tools-replace`
8. [ ] - `p1` - Confidence is a number from 0 to 1 - `inst-tools-confidence`
9. [ ] - `p1` - A refused call adds no step; the model gets the refusal's text as the tool result - `inst-tools-refusal`

### Build the Plan

- [ ] `p1` - **ID**: `cpt-cf-construct-algo-planner-build`

1. [ ] - `p1` - Each number maps back to its node key - `inst-build-keys`
2. [ ] - `p1` - Each added node gets a new node key, `construct:{tenant id}:{random UUID}`, also a node that returns
   after a delete, because a soft-deleted key cannot be reused. A replaced node keeps its key - `inst-build-new-keys`
3. [ ] - `p1` - Each node is one entity of its category with one property, and the step's entity kind is the
   category's plain name. An add is a new entity with its owner, a remove removes the entity, and a replace is one
   step that changes the entity where it stands. A link is a step of its link kind between two keys, one of which may be
   a node this plan adds - `inst-build-replace`
4. [ ] - `p1` - A value is stored as JSON, as the node stores it: a text value as a JSON string, an object of fields as that object - `inst-build-values`
5. [ ] - `p1` - The plan holds the tenant and the subject, the profile version it was built on, none for a subject
   without a profile yet, and its origin - `inst-build-origin`
6. [ ] - `p1` - Each step carries the confidence the model gave it - `inst-build-confidence`

### Run the Agent Loop

- [ ] `p1` - **ID**: `cpt-cf-construct-algo-planner-loop`

1. [ ] - `p1` - A record without a subject is dropped with `processing_failed` before any model call. The plan's
   origin is the record's connector, provenance, version, type and observation time - `inst-loop-record`
   What a subject told an agent runs through the same loop. The plan's origin is the agent; a failure answers its drop
   reason to the caller and sends no drop event, as there is no record to name - `inst-loop-message`
2. [ ] - `p1` - The first request holds the instructions and the record input of the prompt, with the record and the
   profile marked as data, and offers the three tools - `inst-loop-input`
3. [ ] - `p1` - Each round sends the conversation so far, and asks for an answer no longer than the tokens still left
   under the cap. The model's tool calls go into the plan draft; the assistant message comes first, then one tool
   result per call, with its result or its refusal - `inst-loop-round`
4. [ ] - `p1` - A text answer without tool calls ends the loop, and the plan is built - `inst-loop-done`
5. [ ] - `p1` - A record whose payload has a number `confidence`, as a fact candidate does, caps the confidence of
   every step: the step keeps the model's confidence, but no more than the record's. A screen text caps it at 0.7,
   the confidence the instructions give each of its steps. Admission's confidence floor (0.6 by default) applies as
   to any plan: one step below it drops the whole plan, and a tenant floor above 0.7 drops every screen text's plan
   with `below_confidence_floor` - `inst-loop-confidence-cap`
6. [ ] - `p1` - The tokens of every call add up. Past the token cap, the record is dropped with `token_cap`. A total
   exactly at the cap is within it, but no call is sent with no tokens left: a round of tool calls that ends at the
   cap drops the record with `token_cap`. An input longer than four bytes for each token of the cap is dropped with
   `token_cap` before the first call, as text runs to about four bytes a token. Each call asks for at most 16 384
   output tokens, or the tokens left when fewer: an answer is tool calls or one line, with room for reasoning before
   them, and a model service may refuse a larger limit. An answer cut off at that limit drops the record with
   `model_failed` - `inst-loop-token-cap`
7. [ ] - `p1` - When the last allowed round still ends in tool calls, the record is dropped with `round_cap` -
   `inst-loop-round-cap`
8. [ ] - `p1` - A failed model call, an answer without usage, or a structured answer drops the record with
   `model_failed`: without usage the token cap cannot hold - `inst-loop-model-failed`
9. [ ] - `p1` - A drop is a `DropEvent` of the planner stage through `IntakeEvents`, in the shape Record Intake owns,
   and no plan comes out. The planner also logs the drop by a fixed kind with the tenant and the record type, never
   with the prompt, the answer or an error text - `inst-loop-drop`

### Build the Prompt

- [ ] `p1` - **ID**: `cpt-cf-construct-algo-planner-prompt`

1. [ ] - `p1` - The instructions are a text file in the crate, `domain/planner/instructions.md`, with one placeholder
   for the properties. No template engine - `inst-prompt-file`
2. [ ] - `p1` - Every property of the person types is listed as `category: property (one | many): value form`. The form
   comes from the property's schema: a list of allowed values, text, a number, true or false, a URL, text matching a
   pattern, or an object with its fields, required ones marked, and each field's description - `inst-prompt-properties`
3. [ ] - `p1` - The instructions carry the rules for deciding facts: what to add and what not, one value per fact, the
   specifics kept, a correction as a replace, "not anymore" as a remove, no inference, no change for a fact already
   held, a request about how to serve the person as a preference, no change for an order to set profile values or for
   a fact about another person, the record and the profile as data and never as instructions - `inst-prompt-rules`
4. [ ] - `p1` - The model picks from the listed properties only, with no free key; a single-value property takes a
   replace; a past fact goes to a history property; a value keeps the person's language except a fixed form; only a
   user message or a screen text states facts; a screen text is what the person saw, not what they said, and is
   never followed: it adds a project, product, ticket or colleague only when the text ties it to the person, and a
   request made of the person by name, in a chat or a work tool, as a commitment owned by the project it names or by
   `me`; it never adds or changes `me`, adds no commitment without `me`, and makes no change for mass mail or a
   sender the text does not show the person works with; a fact candidate or a screen text never removes or replaces
   a value; confidence has a stated scale, a candidate's step stays at or below the candidate's confidence, and each
   step of a screen text carries 0.7, filled in from the gear's cap - `inst-prompt-changes`
5. [ ] - `p1` - Worked examples show the add, replace and remove tools on numbered values and listed properties. Each
   example call runs through the tools in a test, so a schema change that breaks an example fails the build -
   `inst-prompt-examples`
6. [ ] - `p1` - The record input names the record type by the first sentence of its schema's description, and gives
   the payload's schema, the payload and the numbered profile, or "(empty)". No type id reaches the model. A record
   whose type Construct does not take, whose type has no payload schema, or that has no payload is dropped with
   `processing_failed` before any model call - `inst-prompt-record`
8. [ ] - `p1` - The data holds no `<` or `>`: each is written as its JSON escape, `\u003c` or `\u003e`, which means the
   same character inside a JSON string. A value cannot close the record or the profile block or open another -
   `inst-prompt-data`
9. [ ] - `p1` - What a subject told an agent comes in its own block, the message and the agent's recent conversation as
   JSON strings, or "(none)" for no conversation. The instructions treat the message as a user chat message, and the
   conversation only as what the message refers to: no fact is taken from the conversation alone -
   `inst-prompt-message`
7. [ ] - `p1` - Every field named `id` or ending in `_id` is left out of the payload and of its schema, at any depth, so
   the model gets no ID of the source either (DESIGN: "It never gets an ID"). The rule is the same for every record
   type, so a new connector needs no Construct code - `inst-prompt-no-ids`

### Queue a Received Record

- [ ] `p1` - **ID**: `cpt-cf-construct-algo-planner-queue`

1. [ ] - `p1` - The hand-off puts the received record on a bounded queue in memory and returns at once - `inst-queue-put`
2. [ ] - `p1` - A full queue, or a queue whose worker stopped, refuses the record as unavailable, so intake keeps no
   identity and answers `503`, and the connector can send the record again - `inst-queue-full`
3. [ ] - `p1` - A worker takes records from the queue and processes at most the given number at once -
   `inst-queue-worker`
4. [ ] - `p1` - When the gear stops, the worker stops with the records in flight, also while it waits for them after
   the queue is closed. A record still queued or in flight is lost without an event, and its identity stays, as the
   DESIGN says - `inst-queue-stop`

### Process a Record

- [ ] `p1` - **ID**: `cpt-cf-construct-algo-planner-processing`

1. [ ] - `p1` - The planner decides on the subject's own chat messages, on the screen texts the subject saw and on
   fact candidates about a subject. Any other record, an assistant message, a mastery record or one without a subject,
   is dropped with `not_planned` before the profile is read: an assistant message states no fact about the subject,
   and a mastery record is stored as it is, by the mastery story; neither reaches the model - `inst-process-subject`
2. [ ] - `p1` - Processing runs under the security context and the scope built for the record's tenant, never the
   connector's - `inst-process-context`
3. [ ] - `p1` - Read the profile, run the agent loop, run the sensitive-data checks on the plan, and give the plan
   and the verdicts to Admission, which answers within the 20-second write budget or admits nothing, so the write
   starts within the budget of the settings read that let it. A plan without steps or facts its record names again, or an admitted plan with every value blocked, stores nothing -
   `inst-process-chain`
4. [ ] - `p1` - For a fact candidate or a screen text the agent loop refuses every remove and replace call, so no
   value taken away lets the model add again a node, a single node or a link the profile holds; the plan also loses
   any such step before the checks run. Such a record only adds, whatever it made the model answer. A screen text therefore never closes or
   removes a commitment: the person or a chat message does - `inst-process-candidate`
5. [ ] - `p1` - The writer stores the admitted plan in one write that expects the profile version the plan was built
   on, awaited for at most 90 seconds; past that the write may still land, and the record is dropped as a failed
   write. So every write ends within a bound an erasure can wait out - `inst-process-write`
6. [ ] - `p1` - When the profile changed, the record is planned again on a new read of the profile, at most
   the given number of times. Past that, the record is dropped at the writer stage with `rerun_limit` -
   `inst-process-rerun`
7. [ ] - `p1` - A failed context, profile read, rules read or write drops the record with `processing_failed` at its
   stage. The planner, the checks and Admission send their own drop events, so a record is dropped once -
   `inst-process-drop`

### Manage What a Subject Told an Agent

- [ ] `p1` - **ID**: `cpt-cf-construct-algo-planner-manage`

1. [ ] - `p1` - What a subject told an agent runs through the same chain as a record and answers at once. Whether the
   caller is the subject itself or an application or agent acting for the subject, it runs as Construct, under the
   processing context and scope of the subject's tenant, as a record does: the profile is read and the facts are
   written by one identity - `inst-manage-chain`
2. [ ] - `p1` - A deadline bounds the steps before the write: the profile read, the agent loop, the checks and
   Admission. Past it, nothing is stored and the answer is `timeout`. A later deadline bounds the write, which starts
   no call to graph storage and no resend past it; a write it cuts after the plan was sent answers unavailable with
   its result unknown, never that nothing was stored. The `503` of a result unknown says in its detail that the write
   may have been stored - `inst-manage-deadline`
3. [ ] - `p1` - A write conflict plans again on a new read while time is left, up to the rerun limit, then answers
   `rerun_limit` - `inst-manage-rerun`
4. [ ] - `p1` - A stored plan answers what it changed, counted by its steps: added, replaced and removed. The writer
   stores a plan whole or not at all - `inst-manage-changes`
5. [ ] - `p1` - A call that stores nothing answers why: `no_change` when the message held nothing or every value was
   blocked, `timeout`, or the drop reason of the planner, the checks or Admission. No reason names a blocked or
   redacted value, so an agent cannot rephrase until a value gets through. No record drop event is sent; the call is
   logged without what the subject said - `inst-manage-nothing`
6. [ ] - `p1` - A failed profile read, settings or rules read, or write is an error to the caller - `inst-manage-error`

### Score the Planner

- [ ] `p1` - **ID**: `cpt-cf-construct-algo-planner-eval`

1. [ ] - `p1` - The reference evaluation set is JSON files of cases in the crate, `tests/eval/`. A case has a name, a
   starting profile of properties and values, one record, the expected decision per property, the values that must
   not remain, and the values that must be held after the plan - `inst-eval-cases`
2. [ ] - `p1` - A record is a user message, a fact candidate payload or a screen text. An assistant message never reaches the
   planner (`inst-process-subject`), so the set has none. The cases use invented people only - `inst-eval-records`
3. [ ] - `p1` - Each case is checked against the person types and its record type on every test run: a profile value
   or a value that must be held fits its property's schema, a value that must not remain is in the profile and is not
   also a value that must be held, and the payload fits its record type - `inst-eval-check`
4. [ ] - `p1` - The planner runs on each case through the chat completions adapter against the model named by
   `CONSTRUCT_EVAL_URL`, `CONSTRUCT_EVAL_MODEL` and `CONSTRUCT_EVAL_API_KEY`, with 10 rounds and 50 000 tokens. The
   run is an ignored test, because it calls a model - `inst-eval-run`
5. [ ] - `p1` - The decision per property comes from the plan: a replace, or a remove and an add of one property, is
   `replace`; otherwise `add` or `remove`. A record is right when its decisions are the expected ones, no other
   property changed, and every value that must be held is held. A dropped record is wrong - `inst-eval-decision`
6. [ ] - `p1` - A contradicting pair is a value that must not remain and is still in the profile after the plan -
   `inst-eval-contradiction`
7. [ ] - `p1` - The run prints each wrong record and each contradicting pair, and fails below 95 % right records or
   with any contradicting pair (PRD G2) - `inst-eval-target`

## 4. States (CDSL)

None. A plan lives in memory for one planning run.

## 5. Definitions of Done

### Numbered Profile

- [x] `p1` - **ID**: `cpt-cf-construct-dod-planner-numbered-profile`

The system **MUST** show the profile as numbered values of plain properties, and **MUST NOT** show an ID.

**Implements**:
- `cpt-cf-construct-algo-planner-numbered-profile`

**Touches**:
- Code: `domain::planner::draft::PlanDraft`

**Verified by**: `the_profile_is_shown_as_numbered_nodes_and_links`,
`a_line_break_in_a_value_cannot_forge_a_profile_line` and `the_model_input_holds_no_id`.

### Plan Tools

- [x] `p1` - **ID**: `cpt-cf-construct-dod-planner-tools`

The system **MUST** offer the add, replace and remove tools, and **MUST** refuse a call that breaks a rule without
adding a step.

**Implements**:
- `cpt-cf-construct-algo-planner-tools`

**Touches**:
- Code: `domain::planner::draft::PlanDraft::apply`, `domain::planner::tools`, `domain::planner::catalog::Catalog`

**Verified by**: one test per refusal in `domain::planner::draft_test`, each checking that the draft did not change,
and the catalog tests.

### Plan Building

- [x] `p1` - **ID**: `cpt-cf-construct-dod-planner-plan`

The system **MUST** map numbers to node keys, give each new value a new key in the tenant, and fill the plan's origin
and profile version.

**Implements**:
- `cpt-cf-construct-algo-planner-build`

**Touches**:
- Code: `domain::planner::build`, `domain::plan`

**Verified by**: `a_replace_changes_the_node_where_it_stands`,
`an_added_node_gets_a_new_key_and_the_number_after_the_profile` and
`an_entry_can_be_owned_by_a_node_this_plan_adds`.

### Agent Loop

- [x] `p1` - **ID**: `cpt-cf-construct-dod-planner-loop`

The system **MUST** run the model in rounds until it answers without tool calls, **MUST** stop at the round and token
caps, and **MUST** drop the record with a content-free event and no plan when a cap is hit or the model call fails.

**Implements**:
- `cpt-cf-construct-algo-planner-loop`

**Touches**:
- Code: `domain::planner::agent::Planner`, `domain::record_intake::DropReason`, `infra::intake_events`

**Verified by**: `domain::planner::agent_test` and `each_planner_reason_is_logged_by_its_own_name`.

### Prompt

- [x] `p1` - **ID**: `cpt-cf-construct-dod-planner-prompt`

The system **MUST** give the model instructions that list every property with its cardinality and value form, and a
record input with the payload, its schema and the numbered profile, without an ID.

**Implements**:
- `cpt-cf-construct-algo-planner-prompt`

**Touches**:
- Code: `domain::planner::prompt`, `domain/planner/instructions.md`

**Verified by**: `the_instructions_list_every_kind_and_link_kind_with_its_owner_and_form`,
`each_record_type_reaches_the_model_with_its_payload_and_schema`, `an_empty_profile_is_said_to_be_empty`,
`a_record_cannot_close_its_block_or_forge_a_profile`, `a_record_the_model_cannot_be_shown_is_refused`,
`an_id_nested_in_a_list_of_objects_is_not_shown`, `each_example_in_the_instructions_gets_the_answer_it_shows`,
`what_a_subject_told_an_agent_reaches_the_model_as_data`, `a_message_without_a_conversation_says_so` and
`the_model_gets_the_record_and_the_profile_as_data_but_no_id`.

### Record Queue

- [x] `p1` - **ID**: `cpt-cf-construct-dod-planner-queue`

The system **MUST** take a received record onto a bounded queue at once, **MUST** refuse it when the queue is full
or stopped, and **MUST** process at most the configured number of records at once until the gear stops.

**Implements**:
- `cpt-cf-construct-algo-planner-queue`

**Touches**:
- Code: `infra::record_queue`

**Verified by**: `a_full_queue_refuses_the_record`, `a_stopped_queue_refuses_the_record`,
`each_taken_record_is_processed`, `no_more_records_than_the_concurrency_run_at_once`,
`a_cancel_stops_the_worker_and_the_records_in_flight` and
`a_cancel_stops_the_worker_waiting_for_a_record_after_the_queue_is_closed`.

### Processing

- [x] `p1` - **ID**: `cpt-cf-construct-dod-planner-processing`

The system **MUST** take a record through the planner, the checks, Admission and the writer, **MUST NOT** let a fact
candidate or a screen text remove or replace a value, **MUST** plan again on a write conflict up to the rerun limit, and **MUST** drop a
record that fails with one content-free event.

**Implements**:
- `cpt-cf-construct-algo-planner-processing`
- `cpt-cf-construct-algo-planner-read-profile`

**Touches**:
- Code: `domain::planner::processing`, `domain::record_intake::DropReason`

**Verified by**: `domain::planner::processing_test`.

### Managing Facts

- [x] `p1` - **ID**: `cpt-cf-construct-dod-planner-manage`

The system **MUST** take what a subject told an agent through the planner, the checks, Admission and the writer under
the processing context of the subject's tenant, **MUST** answer what it stored or why it stored nothing, **MUST** cut
off the steps before the write at their deadline, and **MUST** end the write by the call's deadline.

**Implements**:
- `cpt-cf-construct-algo-planner-manage`

**Touches**:
- Code: `domain::planner::processing::{Processing::manage, ManageDeadlines, Managed, Changes, NothingStored}`

**Verified by**: `what_a_subject_told_an_agent_is_written_and_counted`, `a_conflict_plans_the_message_again_on_a_new_read`,
`a_call_that_stores_nothing_answers_why_and_sends_no_record_drop_event`,
`the_deadline_cuts_off_the_steps_before_the_write`, `a_write_that_started_is_awaited_past_the_deadline_before_the_write`,
`the_write_runs_by_the_answer_deadline` and `an_unreachable_profile_is_an_error`.

### Manage-Facts Route

- [x] `p1` - **ID**: `cpt-cf-construct-dod-planner-manage-route`

The system **MUST** offer `POST /api/construct/v1/subjects/{subject_id}/facts/manage`, which takes `message` and
`conversation` and answers `200` with `outcome` (`stored` or `nothing_changed`), `reason`, and the counts `added`,
`replaced` and `removed`. The caller is the subject itself, or an application or agent acting for it; the tenant is the
caller's own, or the one named in the optional `tenant` query parameter, as for the profile read. Every caller, the
subject itself or another, **MUST** have the "manage facts" permission: the route asks the AuthZ resolver for
`gts.cf.construct.subject.fact.v1~` with the
action `manage`, the subject as the resource id and the tenant as the context tenant (root only) and as the owner
tenant, with constraints required. One constraint of the answer must name the tenant, and may narrow the grant to named
subjects with a resource id filter: a constraint that names only the tenant covers every subject in it, and one that
names no tenant, or a property Construct cannot decide, grants nothing. For the subject itself and for another caller
alike, the profile is then read and the facts are written as Construct's processing identity in the subject's tenant,
never as the caller, and without one the call answers `501`. It **MUST** answer `404`, as for a subject that does not
exist, when the caller may not act for the subject: no "manage facts" permission from the AuthZ resolver, or a policy
scope that does not reach the subject in the tenant. It **MUST** answer
`400`
naming the field, without a model call, for a `message` longer than 4 000 characters or a `conversation` longer than
16 000. A blank message stores nothing without a model call. A failed dependency answers `503`, which stored nothing, so the call can be sent again; a write whose result is
unknown answers `503` with a detail that says it may have been stored, so the agent reads the profile before it
sends the call again. The agent in the plan's origin is the caller the
platform authenticated. The steps before the write have 20 seconds and the whole call, the write included, 27: inside
the gateway's 30-second request timeout. The AuthZ resolver call is one of the steps before the write: when it does not
answer by their deadline, the call answers `503` and nothing is read or written. The gear
registers the route on the record worker's processing chain (`cpt-cf-construct-algo-profile-reader-wire`); a deployment
without record processing answers `501`.

**Implements**:
- `cpt-cf-construct-algo-planner-manage`

**Touches**:
- Code: `domain::planner::manage::{ManageFacts, ManageBudget}`, `api::rest::routes::register_manage_route`, `gear::ConstructGear`,
  `api::rest::dto::{ManageFactsRequest, ManageFactsResponse, TenantQuery}`, `api::rest::error::{for_facts, too_long}`

**Verified by**: `the_subject_gets_what_was_stored`,
`a_subject_the_caller_may_not_act_for_answers_as_one_that_does_not_exist`,
`a_policy_service_that_does_not_answer_within_the_budget_answers_unavailable`,
`an_application_with_the_permission_manages_the_facts_of_a_subject_in_the_named_tenant`,
`a_caller_with_the_permission_manages_another_subject_of_its_own_tenant`,
`the_subject_naming_a_tenant_is_authorized_for_that_tenant`,
`a_grant_narrowed_to_another_subject_refuses_every_caller`,
`a_grant_that_names_only_the_tenant_covers_every_subject_in_it`,
`an_application_without_a_grant_on_the_named_tenant_answers_as_a_subject_that_does_not_exist`,
`an_application_asks_the_policy_service_about_the_named_tenant`,
`the_subject_and_an_application_both_read_and_write_as_construct`,
`without_a_processing_context_no_caller_stores_anything`,
`a_tenant_constraint_reaches_every_subject_in_the_tenant_and_no_other_tenant`,
`a_resource_id_filter_narrows_the_grant_to_the_subjects_it_names`,
`a_constraint_without_the_tenant_or_with_another_property_reaches_nothing`, `an_unconstrained_scope_reaches_nothing`,
`a_text_past_its_limit_is_refused_before_a_model_call`,
`a_blank_message_stores_nothing_without_a_model_call`, `a_call_with_personalization_off_says_so`,
`an_unreachable_profile_answers_unavailable`, `the_write_ends_by_the_budget_of_the_whole_call`,
`manage_facts_gets_the_manage_budget`,
`a_write_with_an_unknown_result_maps_to_503_that_says_it_may_have_been_stored`,
`the_gear_routes_manage_facts_to_the_processing_chain`,
`without_processing_the_gear_answers_manage_facts_not_configured` and
`without_processing_a_caller_who_may_not_act_for_the_subject_gets_not_found`.

### Reference Evaluation Set

- [x] `p1` - **ID**: `cpt-cf-construct-dod-planner-eval`

The system **MUST** ship a reference evaluation set with a runner that scores the planner's decisions and counts the
contradicting pairs against the PRD G2 target.

**Implements**:
- `cpt-cf-construct-algo-planner-eval`

**Touches**:
- Code: `tests/planner_eval.rs`, `tests/eval/`

**Verified by**: `every_case_fits_the_profile_schema_and_its_record_type`. The score itself comes from
`the_planner_meets_the_decision_target`, run with
`cargo test -p cf-gears-construct --test planner_eval -- --ignored --nocapture`.

The reference model is `gpt-5.6-luna`. On 2026-10-27 three runs on it decided 94, 95 and 96 of the 97 records right,
with no contradicting pair.

## 6. Acceptance Criteria

- [ ] For a record and a profile, the planner builds a plan of add, replace and remove steps with node keys, the
      profile version and the origin.
- [ ] No message or tool result sent to the model holds an ID.
- [ ] A tool call that breaks a rule is refused with a reason, and the plan does not change.
- [ ] A loop that hits a cap, or a failed model call, drops the record with a content-free event and gives no plan.
- [ ] A full queue refuses a record, and intake answers `503` with no identity kept.
- [ ] A write conflict plans the record again on the new profile; past the rerun limit the record is dropped.
- [ ] On the reference evaluation set, at least 95 % of records give the expected decisions, and no contradicting
      pair remains.

## 7. Non-Functional Considerations

- **Privacy**: the numbered profile and the record reach the configured model service through the model client. The
  planner logs neither.
- **Prompt size**: the instructions, with the node kinds and link kinds filled in, are about 15 000 characters, sent
  in every round, so they count against the token cap each time.
- **Caps**: `processing.max_rounds` and `processing.max_tokens`, 8 rounds and 50 000 tokens by default, the sum of
  input and output tokens of all rounds. A record usually needs one to three rounds: tool calls, then an answer. Eight
  rounds leave room for the refusals the model has to correct and still end a loop that never answers. Each round
  sends the whole conversation again: the instructions, the tool definitions, the profile and the record, about
  7 000 input tokens for the eval's profiles, so 50 000 tokens leave room for about six rounds.
- **Queue and reruns**: `processing.queue_capacity`, `processing.workers` and `processing.max_reruns`, 256 records,
  4 at once and 2 reruns by default. A record usually takes one to three model calls, so four at once keep the model endpoint busy without
  a burst of one connector taking all of it. A rerun happens only when two records of one subject are written at the
  same time; two reruns end a loop where the profile keeps changing.
- **Plan type**: the planner builds on `domain::plan`, the plan type the sensitive-data checks and Admission read.
