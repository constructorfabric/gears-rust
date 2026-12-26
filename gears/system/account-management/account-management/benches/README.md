# Benchmarks of Account Management

## `membership_reader`

Authorization asks on each protected request which groups a user is in
(`IdentityResolverApi::get_direct_group_ids`), and AM answers as the plugin of the Identity Resolver.
This benchmark measures how long the answer takes, and whether that changes when the number of links of
other users grows. The requirement is
`cpt-cf-user-groups-nfr-read-latency`: the p95 grows by at most 10 % from 300,000 links to 3 million
and 30 million.

### How to run it

It needs Docker and nothing else.

```sh
# The baseline of 300,000 links alone, in about a minute. It shows no growth.
cargo bench -p cf-gears-account-management --features integration --bench membership_reader

# The comparison with 3 million links, in about 20 minutes.
BENCH_LINKS=3000000 BENCH_REPETITIONS=200 BENCH_JSON=/tmp/result.json \
  cargo bench -p cf-gears-account-management --features integration --bench membership_reader
```

| Variable | Default | Meaning |
|---|---|---|
| `BENCH_LINKS` | | More numbers of links, separated by commas. Each is a multiple of 300,000, up to 60 million. The baseline is always measured too |
| `BENCH_REPETITIONS` | 8 | Measurements of the reads for each profile, 3 to 1,000. The other scenarios are measured at most 8 times. For a verdict on a machine that does other work too, use 200 or more |
| `BENCH_SECONDS` | 1 | The time of one measurement |
| `BENCH_RATE` | 500 | Reads that start per second |
| `BENCH_JSON` | | A file for the report as JSON |

The benchmark starts only if the disk of the Docker host has three times the space that the links need.
30 million links need about 10 GB, so 30 GB must be free.

The program ends with success only if the p95 grows by at most 10 %, or if you have asked for the
baseline alone. It ends with an error if an answer was wrong, if the p95 grows by more, if a read needs
more than twice the pages of the baseline, or if nobody can tell. It removes its container at the end. If you kill it, remove the
container `am-membership-reader-*` yourself.

### What it does

**The data.** One PostgreSQL server has a database for each profile. Each has the deployment profile of
AM: 100,000 tenants, 300,000 users and 30,000 groups. Only the number of groups in which each of these
users is differs. The tables come from the migrations. The indexes are dropped for the load and then
built again from the text that the database has for them.

**The users that are asked about.** 120 test users have 0, 3, 25, 26, 100 or 200 groups, 20 users for
each number. They are the same in every profile. 200 is the default of
`user_groups.max_groups_per_user`. They are in the tenants whose links grow, so an index that only
finds the tenant does not help. Each one also has two links in another tenant, which no answer may
contain.

**The way of a read.** The program calls the real gear of the Identity Resolver, which calls the plugin of
AM in the same process, as in a deployment with authorization, the resolver and AM in one process. So the
latency has everything that the caller waits for except its own work. See below for the part of the
resolver.

**The answers.** The program knows the right answers, because it has made up the data. It checks each
user in each profile before the first measurement, and each answer of each measurement. A wrong answer
ends the run.

**The load.** The moment of each read is planned in advance, and the program does not wait for earlier
answers. The latency counts from the planned moment. So a slow answer also shows in the reads that had
to wait behind it.

**The scenarios.**

| Scenario | What is different |
|---|---|
| `reads` | Nothing. The threshold is about these |
| `busy_pool` | Ten other tasks take the ten connections of the pool in turn, for 20 ms each |
| `resource_group_traffic` | 500 lookups and 100 changes per second on the tables of Resource Group, on the same server |
| `ceiling` | Four users with as many groups as any configuration allows, at 1/25 of the rate |

Each measurement follows one second of the same load.

**The comparison.** In each repetition the profiles are measured one after the other, first in one order
and then in the other. The growth is computed within each repetition. So a machine that gets slower
during the run does not look like growth.

### How to read the result

The program prints one table with the names of the JSON. A line like `reads.latency.p95.300000` has the
scenario, what was measured and the number of links. Its value is the median of the repetitions, with
the lowest and the highest one in brackets. Times are in milliseconds.

- **`verdict`** is about the p95 of the scenario `reads`. `growth.*.p95` shows it, with 0.1 for 10 %: the
  true median of the growth is between `from` and `to` with a confidence of 95 %. The verdict is `within`
  if all of that range is at most the `threshold`, and `above` if all of it is more. Otherwise it is
  `undecided`, and more repetitions help. It is also `undecided` below six repetitions, after a read with
  an error, and if no growth could be computed.
- **`growth.*.pages`** is how many times the pages of the baseline one read needs. If it is more than
  `most_pages`, the verdict is `above`, whatever the p95 says and however few repetitions there are. The
  number does not depend on the machine: with its index a read needs 4 to 6 pages in every profile, and
  without the index 29 at 300,000 links and 744 at 3 million. The p95 of the same reads grew by 39 % in
  one run and by 6 % in another one, because most of it is the way to the server. The pages count in this
  direction only. Few pages do not make a slow read `within`.
- **`by_size`** has the latency for each number of groups. One read in six is of a user with 200 groups, so
  the p95 of all reads is about the largest answers. These lines are for information.
- **`server_ms`** is the mean time that PostgreSQL itself counts. On a fast network most of a latency is
  still the way to the server and back. That part does not grow, and it can hide a growth in the
  database. This value, its growth and `hits_per_call`, the pages of one read, do not hide it.
- **`first_error`** in the JSON is why the first read of a measurement had no answer. If the benchmark ends
  with an error about a connection, look at the Docker daemon first: near its limit of open files it still
  runs, and new connections to a container hang.
- **`connection_wait`** is the wait in the queue of the pool, and the question to the connection whether it
  still works. It is a part of the latency.
- **The part of the resolver** is in the latency, but in neither `server_ms` nor `connection_wait`. For each
  call the resolver checks the request, finds the plugin in ClientHub, sets its time limit, checks the
  answer (at most 10,000 groups, no nil ID, none twice) and counts the call. It sends no statement, and
  there is no network between the resolver and the plugin. This benchmark does not measure that part on its
  own. It was measured once, on 2026-12-26 on an Apple M5 Pro laptop, with a plugin that has its answer
  ready: 0.4 microseconds for 3 groups, 3 for 200 and 130 for 10,000. That program is not in this
  repository, so take the numbers as an order of magnitude. A read takes about a millisecond, so only the
  scenario `ceiling` can show this part. A resolver in another process costs a network call too, and this
  benchmark does not measure that either.
- **`start_delay`** is how late this program started a read. If it is not far below the latency, the
  program is too slow for the rate, and the numbers are about the program.
- **A machine that stands still for a moment.** With a few long measurements each one contains such a
  moment, and then the p95 is about the machine. With many short ones only some contain one, and the
  median is about the read as long as these are fewer than half. The highest value and the p99 show the
  others. A comparison that has more of them ends undecided.

What the benchmark does not show: the test users stay the same, so their pages are always in the shared
buffers. A user who was not asked about for a long time costs up to as many page reads as `hits_per_call`
says.

The numbers of a run depend on the machine. The result for the release is in
[the design](../../docs/user-groups/DESIGN.md#native-reader-benchmark-plan).

The unit tests of the benchmark and a small run of all of it are in `tests/membership_reader_bench.rs`.
