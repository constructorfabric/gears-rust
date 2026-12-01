# Helpers of the auto demo, sourced by auto.sh.
#
# steps.json is an object: `names` maps $NAME to a persona or tenant id, and
# `steps` lists {id, pattern, mode, action, prove, timeout_s}. A step without
# `mode` runs in both modes. `action` is a list of one-key objects naming what
# the step does. `prove` is a non-empty list of rules: {service, message,
# match} holds for the first line after the step's cursor that carries the
# message and every `field=value` of `match`. A value is literal, $NAME,
# $NAME+<n> (a kept count plus n) or a kept id. Optional: `since` (the step
# whose cursor the rule reads from), `ids` (kept id lists: the rule must hold
# for every id, read from the field `key`), `times` (at_least_once or
# exactly_once) and `every_service` (each service the rule names logs at least
# one of the ids).
#
# Passwords are read from .env by name and go to curl on its standard input;
# tokens stay in shell variables and reach curl the same way, so neither shows
# in a process list or in the output.

TOKEN_URL=https://localhost:8443/realms/expense-reports/protocol/openid-connect/token
API=http://127.0.0.1:8080
BROKER=http://127.0.0.1:8081

# Exits 2 naming the first host tool the demo needs and cannot find.
require_tools() {
  local tool
  if ((BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4))); then
    echo "auto demo: needs bash 4.4 or newer"
    exit 2
  fi
  for tool in docker curl jq timeout; do
    if ! command -v "$tool" > /dev/null 2>&1; then
      echo "auto demo: missing host tool: $tool"
      exit 2
    fi
  done
}

# The instant a step starts from; `docker compose logs --since` takes it.
cursor() {
  date -u +%Y-%m-%dT%H:%M:%S.%NZ
}

# password_of alice: ALICE_PASSWORD from .env, read as text, never sourced.
password_of() {
  local want="${1^^}_PASSWORD" key value
  while IFS='=' read -r key value; do
    if [[ $key == "$want" ]]; then
      printf '%s' "$value"
      return 0
    fi
  done < "$EX/.env"
  return 1
}

# token alice: a fresh access token from the demo-only reports-cli client.
token() {
  password_of "$1" \
    | curl -fsS --cacert "$EX/.certs/ca.pem" \
      -d grant_type=password -d client_id=reports-cli --data-urlencode "username=$1" \
      --data-urlencode password@- "$TOKEN_URL" \
    | jq -er .access_token
}

# call <token> <curl arguments>: the body, then the HTTP status on a line of
# its own.
call() {
  local tok=$1
  shift
  printf 'Authorization: Bearer %s\n' "$tok" | curl -sS -H @- -w '\n%{http_code}' "$@"
}

# line_matches <line> <message> <field=value>...: the line carries the
# message and every pair, each ending at a space or at the end of the line.
# Both sit inside quotes in the patterns, so `*`, `?` and `[` match literally.
line_matches() {
  local line=$1 message=$2 pair
  shift 2
  [[ $line == *": $message "* || $line == *": $message" ]] || return 1
  for pair; do
    [[ $line == *" $pair "* || $line == *" $pair" ]] || return 1
  done
}

# wait_first <seconds> <since>: follows the logs of RULE_SERVICES from the
# cursor and sets MATCHED_LINE to the first line that matches RULE_MESSAGE and
# RULE_PAIRS. Fails when none arrives in time.
wait_first() {
  local secs=$1 since=$2 line pid fd
  MATCHED_LINE=""
  exec {fd}< <(exec timeout "$secs" "${COMPOSE[@]}" logs -f --no-color --since "$since" \
    "${RULE_SERVICES[@]}" 2> /dev/null)
  pid=$!
  while IFS= read -r -u "$fd" line; do
    if line_matches "$line" "$RULE_MESSAGE" "${RULE_PAIRS[@]}"; then
      MATCHED_LINE=$line
      break
    fi
  done
  kill "$pid" 2> /dev/null
  exec {fd}<&-
  [[ -n $MATCHED_LINE ]]
}

# The value of field `key` in a log line, or nothing.
field_of() {
  local line=$1 key=$2
  if [[ $line =~ \ $key=([^ ]+) ]]; then
    printf '%s' "${BASH_REMATCH[1]}"
  fi
}

# wait_ids <seconds> <since> <key>: follows the logs until every id of
# RULE_IDS was seen in field `key` of a matching line. Fails at the timeout.
wait_ids() {
  local secs=$1 since=$2 key=$3 line pid fd id left
  local -A want=()
  for id in "${RULE_IDS[@]}"; do want[$id]=1; done
  left=${#want[@]}
  exec {fd}< <(exec timeout "$secs" "${COMPOSE[@]}" logs -f --no-color --since "$since" \
    "${RULE_SERVICES[@]}" 2> /dev/null)
  pid=$!
  while ((left > 0)) && IFS= read -r -u "$fd" line; do
    line_matches "$line" "$RULE_MESSAGE" "${RULE_PAIRS[@]}" || continue
    id=$(field_of "$line" "$key")
    if [[ -n $id && ${want[$id]:-} == 1 ]]; then
      want[$id]=0
      left=$((left - 1))
    fi
  done
  kill "$pid" 2> /dev/null
  exec {fd}<&-
  ((left == 0))
}

# count_ids <since> <key>: reads the logs once (no follow) and fills
# ID_COUNT (matching lines per id of RULE_IDS), SERVICE_COUNT (such lines per
# service) and ID_LINE (the first such line per id).
count_ids() {
  local since=$1 key=$2 line id service
  local -A want=()
  for id in "${RULE_IDS[@]}"; do want[$id]=1; done
  ID_COUNT=()
  SERVICE_COUNT=()
  ID_LINE=()
  while IFS= read -r line; do
    line_matches "$line" "$RULE_MESSAGE" "${RULE_PAIRS[@]}" || continue
    id=$(field_of "$line" "$key")
    [[ -n $id && ${want[$id]:-} == 1 ]] || continue
    ID_COUNT[$id]=$((${ID_COUNT[$id]:-0} + 1))
    [[ -n ${ID_LINE[$id]:-} ]] || ID_LINE[$id]=$line
    service=${line%% *}
    service=${service%-*}
    SERVICE_COUNT[$service]=$((${SERVICE_COUNT[$service]:-0} + 1))
  done < <("${COMPOSE[@]}" logs --no-color --since "$since" "${RULE_SERVICES[@]}" 2> /dev/null)
}

# feed_reader <user> <dir>: what the page does, in a loop. A fresh token and
# the snapshot's as_of, then the feed from that instant (and from the last
# frame id once there is one) until the feed ends at its lifetime. Writes only
# frame ids (<dir>/<user>.ids) and one line per open (<dir>/<user>.opens).
feed_reader() {
  local user=$1 dir=$2 tok out as_of last curl_pid=""
  trap '[[ -n $curl_pid ]] && kill "$curl_pid" 2> /dev/null; exit 0' TERM
  while :; do
    if tok=$(token "$user") && out=$(call "$tok" "$API/reports/v1/reports?limit=20") \
      && [[ ${out##*$'\n'} == 200 ]]; then
      as_of=$(printf '%s' "${out%$'\n'*}" | jq -r .as_of)
      last=$(tail -n 1 "$dir/$user.ids" 2> /dev/null)
      echo opened >> "$dir/$user.opens"
      {
        printf 'Authorization: Bearer %s\n' "$tok"
        if [[ -n $last ]]; then printf 'Last-Event-ID: %s\n' "$last"; fi
      } | curl -sSNf -H @- -G --data-urlencode "since=$as_of" "$API/reports/v1/feed" \
        2> /dev/null > >(
          while IFS= read -r line; do
            line=${line%$'\r'}
            if [[ $line == "id: "* ]]; then printf '%s\n' "${line#id: }" >> "$dir/$user.ids"; fi
          done
        ) &
      curl_pid=$!
      wait "$curl_pid"
      curl_pid=""
    fi
    # Bounds reopen churn to one open a second when opens are refused; not a
    # latency target: a reopen resumes from the last frame id, so nothing is
    # lost.
    sleep 1
  done
}
