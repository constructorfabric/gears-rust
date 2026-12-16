#!/usr/bin/env bash
# The auto demo: drives the example through the steps of steps.json and proves
# each one by a log line written after the step's cursor.
#
#   ./demo/auto.sh                       starts the example; exits 1 if it already runs
#   ./demo/auto.sh --attached <project>  uses a running compose project
#
# AUTO_DEMO_STEPS names another step file in place of demo/steps.json.
#
# Exit 0 when every step is proved, 1 at the first step that is not, 2 for a
# missing host tool, a wrong argument or an unusable step file.
set -uo pipefail

DEMO=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
EX=$(cd "$DEMO/.." && pwd)
# shellcheck source=lib.sh
. "$DEMO/lib.sh"

require_tools

usage() {
  echo "usage: $0 [--attached <compose project>]"
  exit 2
}

MODE=standalone
case "${1:-}" in
  "") PROJECT=$(sed -n 's/^name: *//p' "$EX/compose.yaml") ;;
  --attached)
    [[ -n ${2:-} ]] || usage
    MODE=attached
    PROJECT=$2
    ;;
  *) usage ;;
esac
STEPS=${AUTO_DEMO_STEPS:-$DEMO/steps.json}

# A step file that proves nothing never passes: it is one JSON document whose
# every step has a positive timeout and at least one rule naming a service and
# a message. The timeout and every count are checked again as whole numbers
# where they are used, and a step that ends without its proof fails the run.
if ! jq -se 'length == 1 and (.[0] |
  (.steps | type == "array" and length > 0)
  and all(.steps[];
    (.timeout_s | type == "number" and . > 0 and . == floor)
    and (.prove | type == "array" and length > 0
      and all(.[]; (.service | type == "string" and length > 0)
        and (.message | type == "string" and length > 0)))))' "$STEPS" > /dev/null; then
  echo "auto demo: $STEPS is not a usable step file"
  exit 2
fi
mapfile -t STEP_LIST < <(jq -c --arg mode "$MODE" '.steps[] | select((.mode // $mode) == $mode)' "$STEPS")
if ((${#STEP_LIST[@]} == 0)); then
  echo "auto demo: $STEPS is not a usable step file: no step for $MODE mode"
  exit 2
fi

cd "$EX" || exit 2
COMPOSE=(docker compose -p "$PROJECT")
mapfile -t ALL_SERVICES < <("${COMPOSE[@]}" config --services 2> /dev/null)
declare -A NAMES=() KEPT=() CURSOR=() ID_COUNT=() SERVICE_COUNT=() ID_LINE=()
while IFS=$'\t' read -r name value; do
  NAMES[$name]=$value
done < <(jq -r '.names | to_entries[] | "\(.key)\t\(.value)"' "$STEPS")
READERS=()
WORK=$(mktemp -d)

# The feed readers end with the demo, on every exit path.
cleanup() {
  local pid
  for pid in "${READERS[@]}"; do kill "$pid" 2> /dev/null; done
  for pid in "${READERS[@]}"; do wait "$pid" 2> /dev/null; done
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

STEP_ID=""

fail() {
  echo "FAIL step $STEP_ID: $1"
  exit 1
}

# resolve <value>: sets RESOLVED to a literal, $NAME, $NAME+<n> or a kept
# value. Never called in a subshell, so its failure ends the demo.
resolve() {
  local value=$1 name add=0
  RESOLVED=$value
  [[ $value == \$* ]] || return 0
  name=${value#\$}
  if [[ $name == *+* ]]; then
    add=${name#*+}
    name=${name%%+*}
    [[ $add =~ ^(0|[1-9][0-9]*)$ ]] || fail "$value: $add is not a whole number"
  fi
  if [[ -n ${NAMES[$name]:-} ]]; then
    RESOLVED=${NAMES[$name]}
  elif [[ -n ${KEPT[$name]:-} ]]; then
    RESOLVED=${KEPT[$name]}
  else
    fail "no value named $name"
  fi
  if ((add != 0)); then
    # Shell arithmetic evaluates a value as an expression and reads a leading
    # zero as octal, so only a plain whole number goes in.
    [[ $RESOLVED =~ ^(0|[1-9][0-9]*)$ ]] || fail "$name is not a whole number: $RESOLVED"
    RESOLVED=$((RESOLVED + add))
  fi
}

# The services a rule names: one name, or a glob such as reports-worker-*.
services_of() {
  local glob=$1 service
  RULE_SERVICES=()
  for service in "${ALL_SERVICES[@]}"; do
    # shellcheck disable=SC2053
    if [[ $service == $glob ]]; then RULE_SERVICES+=("$service"); fi
  done
  ((${#RULE_SERVICES[@]} > 0)) || fail "no service matches $glob"
}

# HTTP_STATUS and HTTP_BODY of `call`'s output.
split_answer() {
  HTTP_STATUS=${1##*$'\n'}
  HTTP_BODY=${1%$'\n'*}
}

expect_status() {
  local want=$1 what=$2
  if [[ $HTTP_STATUS != "$want" ]]; then
    fail "$what answered $HTTP_STATUS, expected $want: $HTTP_BODY"
  fi
}

user_token() {
  TOKEN=$(token "$1") || fail "no token for $1 from the identity provider"
}

# Actions. Each takes its arguments as JSON and the step's timeout.

# Every long-running service healthy and every one-shot job exited 0.
check_ready() {
  local summary
  summary=$("${COMPOSE[@]}" ps -a --format json 2> /dev/null | jq -rs --argjson services "${#ALL_SERVICES[@]}" '
    flatten
    | {
        healthy: [.[] | select(.Health == "healthy")] | length,
        jobs: [.[] | select(.State == "exited" and .ExitCode == 0)] | length,
        total: length
      }
    | if .healthy + .jobs == .total and .total == $services
      then "\(.healthy) services healthy, \(.jobs) jobs completed"
      else empty end')
  [[ -n $summary ]] || fail "not every service of project $PROJECT is ready"
  echo "  $summary"
}

action_start() {
  local timeout=$2
  if [[ -n $("${COMPOSE[@]}" ps -q 2> /dev/null) ]]; then
    fail "project $PROJECT is already running; use --attached $PROJECT"
  fi
  echo "  ./run.sh -d --wait (build, then up; waiting at most ${timeout} s for readiness)"
  if ! "$EX/run.sh" -d --wait --wait-timeout "$timeout" > "$WORK/run.log" 2>&1; then
    tail -n 20 "$WORK/run.log"
    fail "./run.sh -d --wait did not bring the project up"
  fi
  check_ready
}

action_check_ready() {
  check_ready
}

action_compose() {
  local verb=$1 service
  service=$(jq -r .service <<< "$2")
  echo "  docker compose $verb $service"
  "${COMPOSE[@]}" "$verb" "$service" > "$WORK/compose.log" 2>&1 \
    || fail "docker compose $verb $service: $(tail -n 5 "$WORK/compose.log")"
}

action_compose_restart() { action_compose restart "$1"; }
action_compose_stop() { action_compose stop "$1"; }
action_compose_start() { action_compose start "$1"; }

action_wait_for() {
  local timeout=$2
  echo "  waiting for $(jq -r '"\(.service): \(.message)"' <<< "$1")"
  prove_rule "$1" "$((SECONDS + timeout))"
}

action_open_feed() {
  local user
  user=$(jq -r .as <<< "$1")
  feed_reader "$user" "$WORK" &
  READERS+=($!)
  echo "  GET /reports/v1/reports?limit=20 as $user, then GET /reports/v1/feed?since=<as_of>, kept open"
}

action_read_activity() {
  local user keep
  user=$(jq -r .as <<< "$1")
  keep=$(jq -r '.keep // empty' <<< "$1")
  user_token "$user"
  split_answer "$(call "$TOKEN" "$API/reports/v1/tenant-activity")"
  expect_status 200 "GET /reports/v1/tenant-activity as $user"
  local count
  count=$(jq -r .completed_reports <<< "$HTTP_BODY")
  # A kept count can reach shell arithmetic: keep only a count.
  if [[ ! $count =~ ^(0|[1-9][0-9]*)$ ]]; then
    fail "GET /reports/v1/tenant-activity as $user -> $HTTP_STATUS: completed_reports \"$count\" is not a count"
  fi
  echo "  GET /reports/v1/tenant-activity as $user -> 200 completed_reports=$count"
  if [[ -n $keep ]]; then KEPT[$keep]=$count; fi
}

# post_one <user> <body>: sets REPORT_ID.
post_one() {
  user_token "$1"
  split_answer "$(call "$TOKEN" -H 'Content-Type: application/json' -d "$2" "$API/reports/v1/reports")"
  expect_status 202 "POST /reports/v1/reports as $1"
  REPORT_ID=$(jq -r .report_id <<< "$HTTP_BODY")
}

action_post_report() {
  local user body keep
  user=$(jq -r .as <<< "$1")
  body=$(jq -c '{travel_cents, meals_cents}' <<< "$1")
  keep=$(jq -r .keep <<< "$1")
  post_one "$user" "$body"
  KEPT[$keep]=$REPORT_ID
  echo "  POST /reports/v1/reports $body as $user -> 202 report_id=$REPORT_ID ($keep)"
}

action_post_reports() {
  local users count body keep i ids=()
  mapfile -t users < <(jq -r '.as[]' <<< "$1")
  count=$(jq -r .count <<< "$1")
  [[ $count =~ ^[1-9][0-9]*$ ]] || fail "post_reports count $count is not a positive whole number"
  body=$(jq -c '{travel_cents, meals_cents}' <<< "$1")
  keep=$(jq -r .keep <<< "$1")
  for ((i = 0; i < count; i++)); do
    post_one "${users[i % ${#users[@]}]}" "$body"
    ids+=("$REPORT_ID")
  done
  KEPT[$keep]="${ids[*]}"
  echo "  $count x POST /reports/v1/reports $body as ${users[*]} in turn -> 202 each (${keep}1..${keep}$count)"
}

action_read_report() {
  local user report expect
  user=$(jq -r .as <<< "$1")
  resolve "$(jq -r .report <<< "$1")"
  report=$RESOLVED
  expect=$(jq -r .expect <<< "$1")
  user_token "$user"
  split_answer "$(call "$TOKEN" "$API/reports/v1/reports/$report")"
  expect_status "$expect" "GET /reports/v1/reports/$report as $user"
  echo "  GET /reports/v1/reports/$report as $user -> $HTTP_STATUS"
}

# A requested event the broker must refuse: a user publishes into a tenant
# other than her own.
action_publish_event() {
  local user tenant owner event expect
  user=$(jq -r .as <<< "$1")
  resolve "$(jq -r .subject_tenant <<< "$1")"
  tenant=$RESOLVED
  resolve "\$${user^^}"
  owner=$RESOLVED
  expect=$(jq -r .expect <<< "$1")
  event=$(jq -c \
    --arg id "$(< /proc/sys/kernel/random/uuid)" \
    --arg subject "$(< /proc/sys/kernel/random/uuid)" \
    --arg tenant "$tenant" \
    --arg owner "$owner" \
    --arg now "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    '{id: $id, type, subject_tenant: $tenant, source: "auto-demo", subject: $subject,
      subject_type, subject_owner: $owner, occurred_at: $now, data}' <<< "$1")
  user_token "$user"
  split_answer "$(call "$TOKEN" -H 'Content-Type: application/json' -d "$event" "$BROKER/event-broker/v1/events")"
  expect_status "$expect" "POST /event-broker/v1/events as $user"
  echo "  POST /event-broker/v1/events as $user, subject_tenant $tenant -> $HTTP_STATUS"
}

# Rules.

# Prints what a rule expected and the last 20 lines of its services after the
# cursor, then exits 1.
fail_rule() {
  local since=$1 detail=$2
  echo "FAIL step $STEP_ID: expected on ${RULE_SERVICES[*]} after $since: \"$RULE_MESSAGE\" ${RULE_PAIRS[*]}"
  if [[ -n $detail ]]; then echo "  $detail"; fi
  echo "  last 20 lines after the cursor:"
  "${COMPOSE[@]}" logs --no-color --since "$since" "${RULE_SERVICES[@]}" 2> /dev/null | tail -n 20
  exit 1
}

# prove_rule <rule JSON> <deadline in SECONDS>
prove_rule() {
  local rule=$1 deadline=$2 since_step since secs key value name times every
  local -a names=()
  services_of "$(jq -r .service <<< "$rule")"
  RULE_MESSAGE=$(jq -r .message <<< "$rule")
  RULE_PAIRS=()
  while IFS=$'\t' read -r key value; do
    resolve "$value"
    RULE_PAIRS+=("$key=$RESOLVED")
  done < <(jq -r '.match // {} | to_entries[] | "\(.key)\t\(.value)"' <<< "$rule")
  since_step=$(jq -r '.since // empty' <<< "$rule")
  since=${CURSOR[${since_step:-$STEP_ID}]}
  secs=$((deadline - SECONDS))
  if ((secs < 1)); then secs=1; fi

  mapfile -t names < <(jq -r '.ids // [] | .[]' <<< "$rule")
  if ((${#names[@]} == 0)); then
    wait_first "$secs" "$since" || fail_rule "$since" "no such line within the step's timeout"
    echo "    $MATCHED_LINE"
    return
  fi

  RULE_IDS=()
  local -a kept_ids
  for name in "${names[@]}"; do
    # A rule over no ids would hold vacuously.
    [[ -n ${KEPT[$name]:-} ]] || fail "no ids kept as $name"
    read -r -a kept_ids <<< "${KEPT[$name]}"
    RULE_IDS+=("${kept_ids[@]}")
  done
  key=$(jq -r '.key // "report_id"' <<< "$rule")
  times=$(jq -r '.times // "at_least_once"' <<< "$rule")
  every=$(jq -r '.every_service // false' <<< "$rule")
  wait_ids "$secs" "$since" "$key" || true
  count_ids "$since" "$key"

  local id missing=() twice=() service per_service=()
  for id in "${RULE_IDS[@]}"; do
    case "${ID_COUNT[$id]:-0}" in
      0) missing+=("$id") ;;
      1) ;;
      *) if [[ $times == exactly_once ]]; then twice+=("$id=${ID_COUNT[$id]}"); fi ;;
    esac
  done
  for service in "${RULE_SERVICES[@]}"; do
    per_service+=("$service ${SERVICE_COUNT[$service]:-0}")
    if [[ $every == true && -z ${SERVICE_COUNT[$service]:-} ]]; then
      fail_rule "$since" "no line from $service for any of the ${#RULE_IDS[@]} ids"
    fi
  done
  ((${#missing[@]} == 0)) || fail_rule "$since" "no line for $key ${missing[*]}"
  ((${#twice[@]} == 0)) || fail_rule "$since" "more than one line for $key ${twice[*]}"

  if ((${#RULE_IDS[@]} <= 5)); then
    for id in "${RULE_IDS[@]}"; do echo "    ${ID_LINE[$id]}"; done
  fi
  local joined
  joined=$(printf '%s, ' "${per_service[@]}")
  echo "    ${#RULE_IDS[@]} of ${#RULE_IDS[@]} ids: \"$RULE_MESSAGE\" ${times//_/ } (${joined%, })"
}

# Steps.

run_step() {
  local step=$1 timeout pattern action kind args rule deadline
  STEP_ID=$(jq -r .id <<< "$step")
  pattern=$(jq -r .pattern <<< "$step")
  timeout=$(jq -r .timeout_s <<< "$step")
  # jq keeps a number's JSON form (5.0 prints as 5.0, 1e1 as 1E+1), and shell
  # arithmetic takes only a plain whole number.
  [[ $timeout =~ ^[1-9][0-9]*$ ]] || fail "timeout_s $timeout is not a whole number of seconds"
  CURSOR[$STEP_ID]=$(cursor)
  echo "[$STEP_ID] $pattern"
  while IFS= read -r action; do
    kind=$(jq -r 'keys[0]' <<< "$action")
    args=$(jq -c '.[keys[0]]' <<< "$action")
    declare -F "action_$kind" > /dev/null || fail "unknown action $kind"
    "action_$kind" "$args" "$timeout"
  done < <(jq -c '.action[]' <<< "$step")
  deadline=$((SECONDS + timeout))
  while IFS= read -r rule; do
    prove_rule "$rule" "$deadline"
  done < <(jq -c '.prove[]' <<< "$step")
  PROVED=$((PROVED + 1))
}

# A shell error (an arithmetic one, say) ends the step loop early without ending
# the run, so the run passes only when every listed step reached its last line.
PROVED=0
echo "Event Broker showcase - auto demo (project $PROJECT, $MODE)"
for step in "${STEP_LIST[@]}"; do
  run_step "$step"
done
if ((PROVED != ${#STEP_LIST[@]})); then
  echo "auto demo: $PROVED of ${#STEP_LIST[@]} steps proved; a step ended without its proof" >&2
  exit 1
fi

opens() {
  local count=0
  if [[ -e $WORK/$1.opens ]]; then count=$(wc -l < "$WORK/$1.opens"); fi
  echo $((count))
}
echo "feed opens: alice $(opens alice), bob $(opens bob)"
echo "PASS $PROVED/${#STEP_LIST[@]} steps proved in $((SECONDS / 60)) min $((SECONDS % 60)) s"
