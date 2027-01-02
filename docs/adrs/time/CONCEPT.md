# Time in Gears: the key ideas

## Contents

<!-- toc -->
- [1. Overview](#1-overview)
  - [1.1 Document purpose](#11-document-purpose)
  - [1.2 Glossary](#12-glossary)
- [2. How time works today](#2-how-time-works-today)
  - [2.1 Clocks in the operating system](#21-clocks-in-the-operating-system)
  - [2.2 Two kinds of time](#22-two-kinds-of-time)
  - [2.3 Time helpers used in Gears today](#23-time-helpers-used-in-gears-today)
  - [2.4 Tools that keep clocks in sync](#24-tools-that-keep-clocks-in-sync)
  - [2.5 What each job needs](#25-what-each-job-needs)
  - [2.6 What can go wrong with time](#26-what-can-go-wrong-with-time)
  - [2.7 How tests control time today](#27-how-tests-control-time-today)
- [3. The problems](#3-the-problems)
  - [P1. e2e tests can't control timers (except Tokio)](#p1-e2e-tests-cant-control-timers-except-tokio)
  - [P2. Mix or use of wrong time sources for different jobs](#p2-mix-or-use-of-wrong-time-sources-for-different-jobs)
  - [P3. std::time::Instant works differently on Linux, macOS and Windows](#p3-stdtimeinstant-works-differently-on-linux-macos-and-windows)
  - [P4. JWT and TLS checks trust a wrong OS clock](#p4-jwt-and-tls-checks-trust-a-wrong-os-clock)
  - [P5. No single time source and no check that nodes agree](#p5-no-single-time-source-and-no-check-that-nodes-agree)
  - [P6. Clocks on different machines can be far apart](#p6-clocks-on-different-machines-can-be-far-apart)
  - [P7. Wall clock jumps break timeouts and expiry](#p7-wall-clock-jumps-break-timeouts-and-expiry)
  - [P8. "Synced" processes can still be minutes apart](#p8-synced-processes-can-still-be-minutes-apart)
  - [P9. A wrong time from the time source spreads to all nodes](#p9-a-wrong-time-from-the-time-source-spreads-to-all-nodes)
  - [P10. Code can't tell if the time is wrong](#p10-code-cant-tell-if-the-time-is-wrong)
  - [P11. Time can be old when it is stored](#p11-time-can-be-old-when-it-is-stored)
  - [P12. DST breaks local time and calendar intervals](#p12-dst-breaks-local-time-and-calendar-intervals)
  - [Real cases in our code](#real-cases-in-our-code)
  - [Where the proposal solves each problem](#where-the-proposal-solves-each-problem)
- [4. Proposal](#4-proposal)
  - [4.1 Requirements](#41-requirements)
  - [4.2 Decisions](#42-decisions)
  - [4.3 Design overview](#43-design-overview)
  - [4.4 Usage examples](#44-usage-examples)
  - [4.5 One time state per process](#45-one-time-state-per-process)
  - [4.6 Elapsed time](#46-elapsed-time)
  - [4.7 Time authority and agreement](#47-time-authority-and-agreement)
  - [4.8 Corrections, jumps and recovery](#48-corrections-jumps-and-recovery)
  - [4.9 Trust levels and what each operation may do](#49-trust-levels-and-what-each-operation-may-do)
  - [4.10 Security time: JWT and TLS](#410-security-time-jwt-and-tls)
  - [4.11 Database time and shared rows](#411-database-time-and-shared-rows)
  - [4.12 Daylight saving time](#412-daylight-saving-time)
  - [4.13 Moving time in tests](#413-moving-time-in-tests)
  - [4.14 Preventing mistakes](#414-preventing-mistakes)
  - [4.15 Numbers](#415-numbers)
  - [4.16 Guarantees and limits](#416-guarantees-and-limits)
  - [4.17 Risks](#417-risks)
  - [4.18 Scope: initial, later, optional](#418-scope-initial-later-optional)
  - [4.19 Open questions](#419-open-questions)
  - [4.20 How other systems do it](#420-how-other-systems-do-it)
<!-- /toc -->

## 1. Overview

### 1.1 Document purpose

**Status:** draft for agreement. When we agree on this document, we rewrite the
ADRs, the DESIGN, the guides and the code to match it.

This document says **what** we want and **why**. It does not describe code in
detail; the ADRs listed in section 4.2 will.

It is for developers of Gears and toolkit libraries, for reviewers of the time
design, and for operators. You do not need to know much about clocks:
chapter 2 explains what you need.

How to read it:

- Chapter 1: this purpose, and the words we use.
- Chapter 2: how time works today. It proposes nothing.
- Chapter 3: the problems, P1 to P12, from most to least severe, with real
  cases from our code.
- Chapter 4: the proposal. Read sections 4.1 to 4.4 first: requirements,
  decisions, design overview and usage examples. The other sections give the
  details of each part.

Each rule in the proposal has a label:

- **[Initial]**: part of the first version.
- **[Later]**: planned, not needed for the first version.
- **[Optional]**: an improvement we may never need.

In tables, ✅ means "OK" and ❌ means "a problem".

### 1.2 Glossary

**Basic words**

| Word | Meaning |
| --- | --- |
| **Wall time** | A date and time in UTC, for example `2027-04-05 10:00:00 UTC`. In the proposal its type is `GearsTime`. |
| **Elapsed time** | How much time passed inside one process. In the proposal its types are `Instant` and `Duration`. |
| **Local time** | Wall time plus a time zone's rules. It changes with daylight saving time. Only for people to read. |
| **DST** | Daylight saving time: in many countries local time skips one hour in spring and repeats one hour in autumn. UTC has no DST. |
| **Monotonic clock** | An OS clock that only counts up and that nobody can set. Its values mean nothing outside one machine and one boot. |
| **Machine sleep** | Any time the machine or the process is frozen: a closed laptop lid, suspend, hibernate, a paused virtual machine. |
| **NTP** | Network Time Protocol: the usual way an operating system keeps its wall clock correct (section 2.4). |
| **Node** | A machine, virtual machine or container that runs Gears processes. |
| **Edge device** | A computer outside our data center, for example at a customer site, whose clock we do not control. |
| **Lease** | A right of one worker to do a job, for a limited time. |
| **TTL** | Time to live: how long a value, a lease or a cache entry stays valid. |
| **Fence** | A number that grows on every claim of a job, so an old worker cannot write after losing the job. |
| **Pre-condition (C1–C6)** | A state of the system in which a time problem does harm, for example "a wall clock jumps" (section 2.6). |

**Words from the proposal**

| Word | Meaning |
| --- | --- |
| **Gears time** | Wall time from the domain's time authority (section 4.7). Type `GearsTime`. |
| **Coordination domain** | All processes that compare times with each other. Usually the whole deployment. |
| **Time authority** | The one clock a coordination domain follows (section 4.7.2). |
| **Time server** | A small Gear that can be the time authority. It signs its answers and can move time in tests. |
| **Source** | A way to read a clock: the time server, the database, the OS clock. |
| **Sample** | One answer from a source: a time, and how precise it is. |
| **Sync engine** | The part of each process that takes samples and corrects the process's wall time. |
| **Uncertainty** | How far a reading may be from the authority's time, for example ±40 ms (section 4.7.5). |
| **`max_error`** | The largest uncertainty a trusted reading may have. Default 3 s. |
| **Drift** | How fast two clocks move apart, in parts per million (ppm). |
| **Holdover** | No fresh sample, but the last one is still good enough. |
| **Trusted, fresh, settled** | Three levels of confidence in a reading (section 4.7.8). |
| **Conflict** | A sample that does not fit our own estimate. We do not follow it until it is confirmed (section 4.8.3). |
| **Settling** | A waiting period after an unexpected change of the authority's timeline (section 4.8.5). |
| **Local generation** | A number in one process that changes every time its wall time jumps. |
| **Authority generation** | A number that changes every time the authority's timeline jumps. |
| **Test epoch** | A number that changes when a test moves time on purpose. |
| **Witness** | A source we read only to check the authority, never to trust it (section 4.7.9). |
| **Security time** | The time used for JWT and TLS checks. It must be close to real UTC (section 4.10). |

## 2. How time works today

This chapter is for Rust developers who never had to think much about time.
It describes the tools we have today. It proposes nothing.

### 2.1 Clocks in the operating system

Every operating system offers three clocks. Local time is computed from the
wall clock. These four names are used as the **Kind** of every helper in
section 2.3.

| Kind | What it counts | Linux | macOS, iOS | Windows | Safe from jumps | Counts machine sleep |
| --- | --- | --- | --- | --- | --- | --- |
| **Wall, UTC** | Date and time in UTC, as seconds since 1970-01-01 | `CLOCK_REALTIME` | `CLOCK_REALTIME` | `GetSystemTimePreciseAsFileTime` | ❌ Can jump forward and back | ✅ Yes (fixed after wake-up) |
| **Wall, local** | Wall, UTC plus the machine's time zone rules | `localtime_r` | `localtime_r` | `GetLocalTime` | ❌ Jumps like Wall, UTC, and also when DST starts or ends | ✅ Yes |
| **Monotonic, skips sleep** | Time since boot, without sleep | `CLOCK_MONOTONIC` | `CLOCK_UPTIME_RAW` | `QueryUnbiasedInterruptTime` | ✅ Never goes back | ❌ No |
| **Monotonic, counts sleep** | Time since boot, with sleep | `CLOCK_BOOTTIME` | `CLOCK_MONOTONIC` | `QueryPerformanceCounter` | ✅ Never goes back | ✅ Yes |

"Machine sleep" means any time the machine or the process is frozen: a closed
laptop lid, suspend, hibernate, a paused virtual machine.

Things to know:

- **Names are a trap.** `CLOCK_MONOTONIC` skips sleep on Linux but counts it on
  macOS.
- **The wall clock changes for many reasons:** NTP corrections (small ones
  speed the clock up or slow it down a little; large ones make it jump), a
  person changing the date, a virtual machine restored from a snapshot, or a
  device with a dead clock battery that starts in 1970 or at the last saved
  time.
- **Monotonic clocks mean nothing outside one machine and one boot.** A value
  from another machine, or from before a reboot, cannot be compared.
- **Local time** is the wall clock plus time zone rules. With daylight saving
  time (DST), local time skips an hour in spring and repeats an hour in autumn.
  UTC has no DST.
- **Leap seconds.** UTC sometimes gets an extra second. Some systems repeat a
  second, others spread ("smear") it over a day, so two sources can differ by
  up to about half a second on that day. There has been none since 2016, and
  they will stop by 2035.
- **Containers** use the host's clocks and cannot set them. Linux time
  namespaces can shift only the monotonic clocks, not the wall clock.
- **Virtual machines.** What a paused or migrated VM sees depends on the
  hypervisor. NTP fixes its wall clock later, often with a jump.

What each clock is for:

| Clock | Use it for | Do not use it for |
| --- | --- | --- |
| Wall, UTC | Dates that are stored, sent or shown: `created_at`, expiry dates, token expiry, logs, "every day at 09:00" | Timeouts and durations |
| Wall, local | Showing a time to a person | Anything stored, compared or computed |
| Monotonic, skips sleep | How long code ran: benchmarks, CPU work, metrics | Real-world deadlines: leases, TTL |
| Monotonic, counts sleep | "Have 30 seconds passed in the real world?": timeouts, leases, TTL, retry delays | Dates; anything compared with another machine |

Sources: [Linux `clock_gettime`](https://man7.org/linux/man-pages/man2/clock_gettime.2.html),
[macOS `clock_gettime`](https://keith.github.io/xcode-man-pages/clock_gettime.3.html),
[Windows time stamps](https://learn.microsoft.com/en-us/windows/win32/sysinfo/acquiring-high-resolution-time-stamps),
[Windows unbiased interrupt time](https://learn.microsoft.com/en-us/windows/win32/api/realtimeapiset/nf-realtimeapiset-queryunbiasedinterrupttime),
[Rust `Instant`](https://doc.rust-lang.org/std/time/struct.Instant.html).

### 2.2 Two kinds of time

The four OS clocks answer two different questions. Every use of time in our
code is one of these two kinds:

| | **Wall time** | **Elapsed time** |
| --- | --- | --- |
| Question | "What date and time is it?" | "How long has it been?" "Wait 30 seconds." |
| Examples | `created_at`, "the invoice is due", "is this heartbeat from another machine older than 60 s?" | Timeouts, retries, sleeps, intervals, cache TTL, rate limits, local leases |
| OS clocks (section 2.1) | Wall, UTC. Wall, local only for display | Monotonic, counts sleep, or Monotonic, skips sleep |
| Rust types today | `SystemTime`, `OffsetDateTime`, `chrono::DateTime<Utc>`, `jiff::Timestamp` | `std::time::Instant`, `tokio::time::Instant`, `Duration` |
| Meaning outside the process | Yes: stored, sent and compared | No: only inside one machine and one boot |
| Can go backward? | Yes, when someone or something sets the clock (C3) | Never |
| Counts machine sleep? | Yes, after the OS fixes it on wake-up | Depends on the OS (below) |
| Daylight saving time | No effect on UTC. Local time skips or repeats an hour | No effect |

A `Duration` is only a length of time, for example 30 seconds. It is not a
point in time.

**Elapsed time after machine sleep, today.** Code creates a 30-second deadline
with `Instant::now() + 30 s`. 5 seconds pass. The machine sleeps for one hour,
then wakes up.

| Platform | What `Instant` and Tokio timers see after waking |
| --- | --- |
| Linux, macOS | 5 seconds passed. The deadline has 25 seconds left, and `sleep` waits 25 more seconds |
| Windows | One hour passed. The deadline has expired. When Tokio wakes its timers after sleep is not documented |

The same code gives a different result on each OS. Problem P3 (section 3)
describes the harm.

### 2.3 Time helpers used in Gears today

What each column means:

- **Kind:** one of the four kinds in section 2.1, and where its count starts
  (since 1970, since boot, since the process started).
- **What it gives:** where the value really comes from.
- **Safe from DST:** ✅ if the value means the same thing all year. UTC and
  monotonic values are always ✅. Local time is ❌: when DST starts, 02:30 does
  not exist; when it ends, 02:30 happens twice. ⚠️ means it depends on a
  setting, such as a database session's time zone.
- **Safe from OS clock jumps:** ✅ if changing the OS wall clock (a person, an
  NTP jump, a VM snapshot restore) does not change the value or a running wait.
  For database helpers, this is the **database server's** clock.
- **Counts machine sleep:** ✅ if, after the machine sleeps for 10 minutes
  (closed lid, suspend, paused VM), the value has also moved 10 minutes. Wall
  clocks are ✅ because the OS fixes them after wake-up. For database helpers,
  this is the database server, which rarely sleeps.
- **Movable in one process:** can a test make this helper show a different
  time inside one process, without changing the OS clock? ✅ forward and back;
  ⚠️ only forward, or only some code; ❌ no.
- **Movable in a deployment:** the same, but for every process of a test
  deployment at once, including the database.
- **Machines agree:** if two machines read it at the same moment, do they get
  the same value, within a known limit? ✅ yes (for example, one database clock
  for all clients); ⚠️ only as good as each host's NTP, with no known limit; ❌
  no. Monotonic values show —, because comparing them between machines makes
  no sense.
- **Says how trustworthy:** does the helper also tell the code how wrong the
  time may be (an error limit, or "synced / not synced")? Without it, code
  cannot know when to stop trusting the time.
- **Rule:** what this document proposes (chapter 4).

**Rust helpers**

| Helper | Kind | What it gives | Safe from DST | Safe from OS clock jumps | Counts machine sleep | Movable in one process | Movable in a deployment | Machines agree | Says how trustworthy | Rule |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `std::time::SystemTime::now` | Wall, UTC | The OS wall clock. Correct only if the host runs NTP | ✅ | ❌ | ✅ | ❌ | ❌ | ⚠️ only through each host's NTP | ❌ | Banned |
| `std::time::Instant::now` | Monotonic, since boot: skips sleep on Linux and macOS, counts sleep on Windows | Linux `CLOCK_MONOTONIC`, macOS `CLOCK_UPTIME_RAW`, Windows QPC | ✅ | ✅ | ⚠️ Windows yes; Linux, macOS no | ❌ | ❌ | — | ❌ | Banned |
| `std::thread::sleep`, `Condvar::wait_timeout`, `mpsc::Receiver::recv_timeout` | Same as `Instant` | Blocking waits | ✅ | ✅ | ⚠️ like `Instant` | ❌ | ❌ | — | ❌ | Banned |
| `tokio::time` (`Instant`, `sleep`, `timeout`, `interval`) | Same as `Instant`; in paused tests, counts from the pause | Async timers | ✅ | ✅ | ⚠️ like `Instant` | ⚠️ forward only, single-threaded runtime | ❌ | — | ❌ | Banned; wrapped by our API |
| `time::OffsetDateTime::now_utc`, `UtcDateTime::now` | Wall, UTC | `SystemTime` plus date math and formatting | ✅ | ❌ | ✅ | ❌ | ❌ | ⚠️ host NTP | ❌ | `now` banned; the types are allowed |
| `chrono::Utc::now` | Wall, UTC | Same as above | ✅ | ❌ | ✅ | ❌ | ❌ | ⚠️ host NTP | ❌ | `now` banned; types only at the edges |
| `jiff::Timestamp::now` (Kubernetes plugins) | Wall, UTC | Same as above, with correct time zone math | ✅ | ❌ | ✅ | ❌ | ❌ | ⚠️ host NTP | ❌ | `now` banned; types for the Kubernetes API and the local-time helper |
| `OffsetDateTime::now_local`, `chrono::Local::now`, `jiff::Zoned::now` | Wall, local | UTC plus the machine's time zone | ❌ an hour skips or repeats | ❌ | ✅ | ❌ | ❌ | ❌ machines may have different zones | ❌ | Banned |
| `governor` default clock (`quanta`) | Monotonic, since boot (CPU counter); sleep depends on the platform | Rate limiter time | ✅ | ✅ | ⚠️ depends on the platform | ⚠️ its own fake clock | ❌ | — | ❌ | Banned; adapter to our clock |
| Fake clock crates (for example `mock_instant`) | Fake: set by the test | A clock the test sets | ✅ | ✅ | — | ⚠️ only code that uses it | ❌ | — | ❌ | Not used |
| Timers inside libraries (apalis via `futures-timer`, sqlx pool, hyper, reqwest, tonic, OpenTelemetry) | Same as `Instant` | Hidden timeouts and intervals | ✅ | ✅ | ⚠️ like `Instant` | ❌ | ❌ | — | ❌ | Cannot be controlled (section 4.16.3) |

**Database helpers**

| Helper | Kind | What it gives | Safe from DST | Safe from OS clock jumps | Counts machine sleep | Movable in one process | Movable in a deployment | Machines agree | Says how trustworthy | Rule |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **PostgreSQL** | | | | | | | | | | |
| `now()`, `CURRENT_TIMESTAMP`, `transaction_timestamp()` | Wall, UTC (`timestamptz`) | The server's clock **at the start of the transaction**. It does not move while the transaction runs | ✅ (⚠️ when cast to `timestamp`, uses the session time zone) | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Banned. Today `bss/libs/coord` lease checks use `transaction_timestamp()` |
| `statement_timestamp()` | Wall, UTC | The server's clock at the start of the current statement | ✅ | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Banned |
| `clock_timestamp()` | Wall, UTC | The server's clock **when evaluated**; it can change inside one statement | ✅ | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Only through `toolkit-db` helpers |
| `EXTRACT(EPOCH FROM clock_timestamp())` | Wall, UTC, seconds since 1970 | Same clock, as a number | ✅ | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Only through `toolkit-db` helpers |
| `LOCALTIMESTAMP`, `LOCALTIME` | Wall, local (session time zone), no zone stored | Transaction start | ❌ | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Banned |
| `CURRENT_DATE` | Wall, local date (session time zone) | Today's date where the session is, at transaction start | ❌ the date changes at local midnight; two sessions can disagree | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Banned in code; used today only in ledger and orders tests |
| `CURRENT_TIME` | Wall, local time of day with an offset (`timetz`), no date | Transaction start | ⚠️ has an offset but no date, so it can't measure time between days | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Banned |
| `timeofday()` | Wall, as **text** in the session time zone | The server's clock when evaluated | ⚠️ safe only if the text is parsed with its zone | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Banned |
| **SQLite** (runs inside the app process, so it reads the **app machine's** clock) | | | | | | | | | | |
| `datetime('now')`, `julianday('now')`, `CURRENT_TIMESTAMP` in a query | Wall, UTC | The app machine's clock; one value per statement step | ✅ | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ⚠️ one machine only | ❌ | Only through `toolkit-db` helpers, one machine only |
| `unixepoch('now')`, `unixepoch('now', 'subsec')`, `strftime('%s', 'now')` | Wall, UTC, seconds since 1970 (`subsec`: milliseconds) | Same clock, as a number. `unixepoch` needs SQLite 3.38 or newer | ✅ | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ⚠️ one machine only | ❌ | Only through `toolkit-db` helpers, one machine only |
| `date('now')`, `time('now')` | Wall, UTC date or time of day only | Same clock, only part of it | ✅ but can't measure time between days | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ⚠️ one machine only | ❌ | Banned |
| Any of the above with the `'localtime'` modifier | Wall, local (the app machine's time zone) | Same clock, converted to local time | ❌ | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ⚠️ one machine only | ❌ | Banned |
| **MySQL and MariaDB** | | | | | | | | | | |
| `NOW()`, `CURRENT_TIMESTAMP`, `LOCALTIMESTAMP`, `LOCALTIME` | Wall, local (the session time zone) | The server's clock at the start of the statement | ⚠️ safe only when the session time zone is UTC | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Banned |
| `SYSDATE()` | Wall, local (session time zone) | The server's clock **when evaluated**, not at statement start (unless the server runs with `--sysdate-is-now`) | ⚠️ as above | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Banned |
| `UTC_TIMESTAMP(6)` | Wall, UTC | The server's clock at the start of the statement | ✅ | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Only through `toolkit-db` helpers |
| `UNIX_TIMESTAMP()` (no argument) | Wall, UTC, seconds since 1970 | Same clock, as a number | ✅ | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Allowed through `toolkit-db` helpers |
| `CURDATE()`, `CURTIME()` | Wall, local date or time of day | Statement start | ❌ | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Banned |
| `UTC_DATE()`, `UTC_TIME()` | Wall, UTC date or time of day only | Statement start | ✅ but can't measure time between days | ❌ the database server's clock can jump | ✅ | ❌ | ❌ | ✅ one clock for all its clients | ❌ | Banned |
| `UNIX_TIMESTAMP(value)`, `FROM_UNIXTIME(n)` | Conversion, not a clock | Read a stored value using the **session time zone** | ⚠️ wrong when the session zone is not UTC | — | — | — | — | — | — | Only with the session time zone set to UTC |
| PostgreSQL schema default `DEFAULT now()` on a `timestamptz` column | Wall, UTC | `now()` at the start of the inserting transaction, written by the database, not by our code | ✅ | ❌ | ✅ | ❌ | ❌ | ✅ | ❌ | Banned in new code; old tables on a baseline (section 4.11.6) |
| MySQL schema default `DEFAULT CURRENT_TIMESTAMP`, `ON UPDATE CURRENT_TIMESTAMP` | `TIMESTAMP` column: Wall, UTC (MySQL converts it). `DATETIME` column: Wall, local (the session's time zone, stored as is) | The statement's start time, written by the database | ⚠️ ✅ for `TIMESTAMP`, ❌ for `DATETIME` | ❌ | ✅ | ❌ | ❌ | ✅ | ❌ | Banned in new code; old tables on a baseline (section 4.11.6) |
| SQLite schema default `DEFAULT CURRENT_TIMESTAMP` | Wall, UTC | The app machine's clock, as text with whole seconds only | ✅ | ❌ | ✅ | ❌ | ❌ | ⚠️ one machine only | ❌ | Banned in new code; old tables on a baseline (section 4.11.6) |
| Triggers and database jobs that read the clock | The same as the function they call | Hidden clock reads inside the database | Like that function | ❌ | ✅ | ❌ | ❌ | ✅ | ❌ | Banned |

Notes on the database helpers:

- **Precision differs.** PostgreSQL and MySQL `(6)` give microseconds. SQLite
  gives milliseconds at best, and whole seconds for `CURRENT_TIMESTAMP`.
- **"One day" is not always 24 hours.** In PostgreSQL, `+ INTERVAL '1 day'`
  on a `timestamptz` follows the session's calendar, so across a DST change it
  can add 23 or 25 hours. `+ INTERVAL '24 hours'` always adds 24 hours. Timeouts
  and TTL must use fixed units (seconds, hours), never days or months
  (section 4.12).
- **The session time zone matters.** Every "Wall, local" helper above changes
  meaning when a connection pool or a server default sets a different zone.
  Today the sqlx driver sets MySQL sessions to UTC by default, but `toolkit-db`
  lets configuration turn this off (see MySQL time is UTC only because of a
  driver default (Case 10)). **Proposed [Initial]:**
  `toolkit-db` sets the session time zone to UTC on every connection.
- **No database gives a monotonic clock.** Every helper above reads the database
  server's wall clock, so it can jump when that clock is set. Elapsed time
  always comes from our own process (section 4.6.1).
- **MariaDB 11.7 and newer** return `NOW()` and `CURRENT_TIMESTAMP` as a
  `TIMESTAMP` (a UTC instant). We still ban them, because the same SQL means
  different things on older MariaDB and on MySQL.

Schema defaults and triggers are the hardest to see: the database writes the
time, so the Rust code that later compares it with its own clock does not show
that two clocks are mixed (see the upload reaper can delete an upload that is
still running (Case 7), section 3). About 40 files use them today.

**Gears time server**

| Helper | Kind | What it gives | Safe from DST | Safe from OS clock jumps | Counts machine sleep | Movable in one process | Movable in a deployment | Machines agree | Says how trustworthy | Rule |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `toolkit-time` (proposed) | Wall, UTC, since 1970; Monotonic, counts sleep, since the process started | One process time state | ✅ | ✅ unexpected samples need confirmation | ✅ Linux, macOS, Windows | ✅ wall and elapsed, together or separately | ✅ through the time server | ✅ under the conditions in section 4.7.7 | ✅ trusted, fresh, settled | The API for toolkit libraries |
| `time-server-sdk` (proposed) | Same, plus the sync engine | Re-exports for Gear code | ✅ | ✅ | ✅ | ✅ plus simulated hosts | ✅ acknowledges moves | ✅ signed answers, holdover, settling | ✅ | The one import for Gear code |

`toolkit-time` and `time-server-sdk` behave the same way on every operating
system. What they guarantee:

| Guarantee | Without it | How |
| --- | --- | --- |
| Elapsed time counts machine sleep on every OS | A lease or TTL lasts longer on Linux and macOS after a lid close or VM pause (P3) | One elapsed clock that counts sleep (section 4.6.1). Each OS reports sleep in its own way, with the same result (section 4.6.4). Where sleep can't be measured, the process becomes untrusted |
| Tests can move wall time and elapsed time, in one process or the whole deployment | e2e tests can't move timeouts, TTL or leases (P1) | One move operation for wall time, elapsed time or both, in one process or the whole deployment (section 4.13.1) |
| "Synced" means synced with the domain's one authority | Two "synced" processes can be minutes apart (P8) | Only the domain's authority counts. A reading is trusted only when its uncertainty is at most `max_error`, with no open conflict (sections 4.7.2 and 4.7.8) |
| Every reading says how far it can be trusted | Code can't tell "good enough to renew my own lease" from "good enough to delete someone else's data" (P10) | Three levels: trusted, fresh, settled. Each operation asks for the level it needs, and the API refuses the rest (section 4.9) |

One limit stays, because no design can remove it: two machines agree
only within a known bound, and only under the conditions in section 4.7.7. The
proposal makes this visible to code instead of hiding it.

**Other sources**

| Helper | Kind | What it gives | Safe from DST | Safe from OS clock jumps | Counts machine sleep | Movable in one process | Movable in a deployment | Machines agree | Says how trustworthy | Rule |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Kubernetes `Lease` objects (leader election, cluster plugin) | Wall, UTC, since 1970, from each client's own clock | `renewTime`, `acquireTime` | ✅ | ❌ | ✅ | ❌ | ❌ | ❌ each client writes its own clock | ❌ | Never compare with our own wall clock; measure changes on our elapsed clock, like client-go |
| Timers in other servers (Redis TTL, Kafka session timeouts, identity provider token lifetimes) | Monotonic, on that server | Expiry decided by another machine | ✅ | ⚠️ depends on the server | ⚠️ depends on the server | ❌ | ❌ | — | ❌ | Cannot be controlled (section 4.16.3) |

### 2.4 Tools that keep clocks in sync

These tools set the **operating system's** wall clock. Rust code only reads
the result.

| Tool | Where | What it does | Typical accuracy |
| --- | --- | --- | --- |
| **NTP** (Network Time Protocol) | Everywhere | Asks time servers over UDP and corrects the clock: small errors by changing its speed, large errors by jumping | 1–50 ms over the internet; better in a LAN |
| **chrony** (`chronyd`) | Most Linux servers (default on RHEL and Fedora) | An NTP client and server. Often configured to jump the clock at start if it is more than 1 s off (`makestep`) | Sub-millisecond in a good network |
| **systemd-timesyncd** | Many Ubuntu and Debian systems | A simple NTP client only; it cannot serve time | Tens of ms |
| **ntpd**, **ntpsec** | Older Linux and Unix systems | The original NTP daemon | Like chrony |
| **Windows Time** (`w32time`) | Windows | Syncs the clock; standalone PCs sync only about once a week by default | Seconds by default; 1 ms when configured on servers |
| **`timed`** | macOS | Apple's time daemon | Tens of ms |
| **PTP** (IEEE 1588, `ptp4l`, `phc2sys`) | Data centers with special network cards | Hardware time stamps on the network | Below a microsecond |
| **Cloud time services** | AWS (169.254.169.123), Google Cloud, Azure | NTP or PTP from the cloud provider, usually read by chrony. Google and AWS smear leap seconds | About 1 ms or better |
| **NTS** (Network Time Security, RFC 8915) | chrony 4 and newer | NTP with authentication, so answers cannot be forged | Like NTP |
| **Mobile networks, GPS** | Phones, some edge devices | Time from the cell network or satellites | From a second (network) to below a microsecond (GPS) |

What these tools **cannot** do:

- Make an unmanaged edge device sync. A firewall can block NTP, and a user can
  turn it off or change the date.
- Tell an application how wrong the clock is. Only Linux reports "synced" and
  an error estimate through the kernel.
- Prevent jumps. A clock that is far off is jumped, not slowly corrected.
- Keep two machines with different time sources in agreement.

### 2.5 What each job needs

The four kinds of time are the ones in section 2.1. "Gears time" is
Wall, UTC from the domain's time authority (section 4.7).

| Job | Kind of time | Extra conditions | Why |
| --- | --- | --- | --- |
| Timeout, `sleep`, `interval`, retry delay and retry budget | **Monotonic, counts sleep** | — | After an hour of sleep the connection is usually dead; waiting longer helps nobody |
| HTTP request budget, database query timeout | **Monotonic, counts sleep** | — | Same as above |
| Cache TTL | **Monotonic, counts sleep** | — | An hour of sleep must expire a 30-second entry |
| Rate limiter | **Monotonic, counts sleep** | Refill never goes above the maximum | Both monotonic kinds work; one clock is simpler |
| Idle or session timeout ("log out after 15 minutes") | **Monotonic, counts sleep** | — | The user really was away |
| Heartbeat, "peer is dead" detection | **Monotonic, counts sleep** | — | Peers stopped waiting for us during our sleep too |
| A worker's own lease ("when must I stop?") | **Monotonic, counts sleep** | Measured from when the claim was **sent** | Must end no later than the shared lease |
| Holdover: how long since the last time sample | **Monotonic, counts sleep** | — | Clock drift keeps adding up during sleep; skipping it would make uncertainty look too small |
| Stall detector, watchdog ("task stuck for 60 s") | **Monotonic, skips sleep** | Or restart timing on the wake-up signal | Counting sleep would report a false "stuck for 1 hour" |
| Event-loop lag, CPU work budget, profiling spans, benchmarks | **Monotonic, skips sleep** | Real time, never moved by tests | We measure our own work; sleep is not work |
| Shared lease or claim row ("when may others take over?") | **Wall, UTC** | One clock for everyone: the database clock, or Gears time with a margin | Machines must agree |
| `created_at`, `updated_at`, event time | **Wall, UTC** | Gears time | Stored and compared on other machines |
| Billing period, expiry dates, API key expiry | **Wall, UTC** | Gears time; calendar math done with time zone rules | Stored, and other people rely on them |
| Retention ("delete after 30 days") | **Wall, UTC** | Gears time, settled, with a safety margin | Deleting early cannot be undone |
| Persisted job schedule ("run at 12:00 UTC") | **Wall, UTC** | The database clock or Gears time | Any node may run the job |
| JWT `exp`/`nbf`, TLS certificate dates | **Wall, UTC** | Security time: close to **real** UTC | Other systems check them against real UTC |
| Log timestamps | **Wall, UTC** | Best effort; never blocks | Logs must always be written |
| "Every day at 09:00 Berlin" | **Wall, UTC** + time zone rules | Compute the next UTC moment each time, from the IANA rules | DST changes which UTC time 09:00 is |
| Showing a time to a person | **Wall, local** | Converted from Wall, UTC only for display | Local time is for people, not for logic |
| Stopping a stale worker from writing | **Not a clock**: a fence number | — | No clock can guarantee who owns a job |
| Order of events across machines | **Not a clock**: sequence numbers, fences or hybrid logical clocks | — | Clocks are never exact enough for ordering |

**Rules that follow from the table:**

- Wall, local is used only for display. Nothing stored, compared or computed
  uses it.
- Monotonic, skips sleep is used only to **measure** our own work. It never
  drives a wait, a deadline or an expiry.
- Every wait and expiry uses Monotonic, counts sleep. A mistake here is safe: at
  worst something expires early after a wake-up. The opposite mistake gives two
  leaders or an expired lease that still looks valid.

### 2.6 What can go wrong with time

The problems in section 3 do harm only when the system is in one of the states
below. We call these states **pre-conditions** and give each one an ID. Every
problem names the pre-conditions it needs.

| ID | Pre-condition | In short |
| --- | --- | --- |
| **C1** | A node's wall time (UTC) is not real UTC | One machine shows the wrong date or time |
| **C2** | Nodes disagree on wall time (UTC) | Two machines, or a machine and the database, show different times at the same moment |
| **C3** | A wall clock jumps | The wall time on one machine suddenly moves forward or back |
| **C4** | A machine or VM stops, and its clocks may not count it | The whole machine is asleep or paused; time passes for everyone else |
| **C5** | A process stalls while its clocks keep running | The machine runs, but our code does not get to run for a while |
| **C6** | Local time rules change | DST starts or ends, or a country changes its time zone rules |

C1 to C3 are about wall time. C4 and C5 are about elapsed time. C6 is about
local time only.

#### C1. A node's wall time (UTC) is not real UTC

**Why it happens.** A computer's clock is a quartz crystal. Its speed changes
with temperature and age, by about 20–100 parts per million (ppm). 50 ppm is
about 4 seconds a day, or 2 minutes a month. Only a sync tool (section 2.4)
keeps the clock right, and that tool is a separate service that can fail
without anyone noticing. So a clock is wrong whenever sync is missing, broken
or slow, or when something sets the clock to a wrong value.

How it happens:

- **NTP is not set up, or is broken.** A firewall blocks UDP port 123, the NTP
  server name does not resolve, the service is turned off, or the image was
  built without it. The clock then drifts a few seconds a day.
- **The NTP server itself is wrong.** A misconfigured or attacked upstream
  server gives a wrong time, and plain NTP has no authentication. Every
  machine that uses it follows it.
- **The VM was frozen and then resumed.** On KVM/QEMU, the guest's clocks stop
  during the freeze, so after it resumes the wall time is behind by the freeze
  length, until NTP fixes it (C4).
- **The VM or disk was restored from a snapshot or backup.** The machine starts
  with the time from when the snapshot was taken: hours, days or a year
  behind.
- **The machine starts without a correct clock.** A dead clock battery, or a
  board without one (many edge devices), starts at 1970 or at the build date,
  until the network is up and NTP answers.
- **A container starts before the host is synced.** Containers use the host's
  clock. Right after a host boots, it may still be wrong.
- **An unmanaged environment.** Edge devices run in places we do not control: a
  customer site, a factory, a shop. NTP may be blocked, the device may be
  offline for weeks, and a user can change the date by hand.
- **Windows syncs rarely.** A standalone Windows PC syncs about once a week by
  default, so it can drift for days.
- **Someone sets the date on purpose.** A person tests something, works around
  an expired license, or an attacker sets the date back to reuse old tokens.

#### C2. Nodes disagree on wall time (UTC)

**Why it happens.** Each machine has its own clock and its own sync. Nothing
makes two machines agree unless they follow the same source and both follow
it well. "Machine" includes database servers: `NOW()` reads the database
server's clock, not ours.

How it happens:

- **C1 on any one node.** If one node is wrong, it disagrees with the others.
- **Nodes follow different sources.** One node syncs with the cloud
  provider's server, another with a public pool, the database with the
  data center's own server. Each is "synced", but to a different time.
- **Leap seconds are handled differently.** Google and AWS spread a leap
  second over many hours ("smear"); other servers insert it at once. On that
  day, machines with different sources differ by up to 0.5 seconds.
- **Different sync tools and settings.** One node jumps large errors at once,
  another corrects them slowly over hours.
- **The network delay is not symmetric.** NTP assumes the way there and back
  takes the same time. When it does not, every reading is off by half the
  difference. This adds milliseconds, more on mobile or satellite links.

#### C3. A wall clock jumps

**Why it happens.** When a clock is far off, sync tools set it to the right
value at once instead of correcting it slowly. Any set of the clock is a jump
for the code that reads it. Jumps can go back as well as forward.

How it happens:

- **NTP corrects a large error.** chrony jumps the clock at start if it is
  more than 1 second off (`makestep`). Other tools jump when the error is too
  large to correct slowly.
- **A machine that was wrong (C1) is fixed.** Every fix of C1 is a jump: after
  NTP comes back, after a VM resumes, after an operator corrects the date.
- **A snapshot or backup is restored.** The clock jumps back to the time of the
  snapshot, then forward again when NTP corrects it.
- **Windows weekly sync.** After a week of drift, the clock is corrected at
  once.
- **A person or a script sets the date.**

#### C4. A machine or VM stops, and its clocks may not count it

**Why it happens.** Some clocks stop when the machine stops. On Linux and
macOS, `std::time::Instant` and Tokio's clock skip sleep (section 2.1). When a
hypervisor pauses a VM, it may stop **all** the guest's clocks, so the guest
cannot see the pause at all. For the rest of the system, time went on: leases
expired, servers closed sessions, other nodes took over.

How it happens:

- **A laptop lid is closed** or the machine goes to sleep.
- **An edge device suspends** to save power.
- **The hypervisor pauses the VM** while it waits for distributed storage (for
  example Ceph or iSCSI in OpenStack and Proxmox) or during a network incident.
  This can last 10–60 seconds, and often hits many VMs at once.
- **Live migration** to another host. Public clouds keep the pause under 1
  second; private clouds can take longer.
- **A VM snapshot** is taken, or the VM is saved and restored.

On KVM/QEMU, a hypervisor pause stops every guest clock, including the ones
that count sleep. VMware and Hyper-V behave differently.

#### C5. A process stalls while its clocks keep running

**Why it happens.** Our code checks something, then waits, then acts. The
clocks are correct, but the check is old by the time we act.

How it happens:

- **Waiting for a resource:** a full database connection pool, a lock, a slow
  disk or network file system.
- **A busy runtime:** blocking code on Tokio worker threads, too many tasks,
  CPU limits in a container.
- **The host is overloaded:** the hypervisor runs other VMs on our CPU ("steal
  time"), or the machine swaps memory to disk.
- **The process is stopped:** a container is paused, or a debugger or
  `SIGSTOP` stops it.

#### C6. Local time rules change

**Why it happens.** Local time is UTC plus rules that people make. The rules
change twice a year for DST in many countries, and sometimes for good, when a
government decides. UTC itself never has DST.

How it happens:

- **DST starts:** one local hour does not exist (02:00–03:00 is skipped).
- **DST ends:** one local hour happens twice.
- **A country changes its rules,** sometimes with only weeks of notice. Until
  the time zone database (`tzdata`) on a machine is updated, it computes the
  wrong local time.
- **Machines use different zones.** A server or database session set to a local
  zone, not UTC, gives local times without saying so (see MySQL time is UTC
  only because of a driver default (Case 10)).

### 2.7 How tests control time today

- **Tokio's paused time** (`tokio::time::pause`, `advance`) moves Tokio timers
  forward in one single-threaded test. It does not move wall clock reads,
  `std::time::Instant`, library timers, the database clock or other processes.
  When it moves, all timers that expired fire together, in any order.
- **Fake clocks** move only code that is written to use them.
- **The OS clock** cannot be changed safely in a test: it needs admin rights
  and affects every program on the machine.
- **Machine sleep** cannot be simulated at all.

So an e2e test of a 90-second takeover waits 90 real seconds, and "what
happens after 30 days" cannot be tested end to end.

## 3. The problems

Today our code has about 3,000 direct time calls: about 1,350 `tokio::time`
calls, about 860 `Instant::now()` calls, and about 800 wall clock reads. They
cause the problems below.

| Problem | Severity | Pre-condition (section 2.6) |
| --- | --- | --- |
| P1. e2e tests can't control timers (except Tokio) | High | None at runtime: always true. No test can create C1–C6 |
| P2. Mix or use of wrong time sources for different jobs | High | C2 (nodes disagree on wall time (UTC)); also C3 (a wall clock jumps), C4 (a machine or VM stops, and its clocks may not count it) |
| P3. std::time::Instant works differently on Linux, macOS and Windows | High | C4 (a machine or VM stops, and its clocks may not count it) |
| P4. JWT and TLS checks trust a wrong OS clock | High | C1 (a node's wall time (UTC) is not real UTC) |
| P5. No single time source and no check that nodes agree | High | C1 (a node's wall time (UTC) is not real UTC) or C2 (nodes disagree on wall time (UTC)), on any node, unnoticed |
| P6. Clocks on different machines can be far apart | Medium | C2 (nodes disagree on wall time (UTC)) |
| P7. Wall clock jumps break timeouts and expiry | Medium | C3 (a wall clock jumps) |
| P8. "Synced" processes can still be minutes apart | Medium | C2 (nodes disagree on wall time (UTC)), between time sources (time server, database, host clock) |
| P9. A wrong time from the time source spreads to all nodes | Medium | C1 (a node's wall time (UTC) is not real UTC) or C3 (a wall clock jumps), on the time source |
| P10. Code can't tell if the time is wrong | Medium | C1 (a node's wall time (UTC) is not real UTC), C2 (nodes disagree on wall time (UTC)) or C3 (a wall clock jumps), during a decision that can't be undone |
| P11. Time can be old when it is stored | Low | C5 (a process stalls while its clocks keep running); also C4 (a machine or VM stops, and its clocks may not count it) |
| P12. DST breaks local time and calendar intervals | Low | C6 (local time rules change) |

Severity uses the same scale as [Real cases in our code](#real-cases-in-our-code):
what really happens in our deployments, not the worst case on paper.

### P1. e2e tests can't control timers (except Tokio)

**Severity: High.** Every timeout, lease, TTL and retention rule is tested only in pieces, never as a whole system. Bugs such as two leaders after a pause (Case 3) or a reaper that deletes a running upload (Case 7) pass every test today.

**Pre-condition:** None at runtime: it is always true. It means that no test can create C1–C6, so harm from them is found only in production.

Tokio's paused time moves only Tokio timers, only forward, in one process
(section 2.7). Nothing moves wall time, the database clock, library timers or
other processes, and nothing simulates machine sleep.

Example: to test that a job is taken over after a 90-second lease, an e2e test
must wait 90 real seconds. To test retention after 30 days, it cannot.

### P2. Mix or use of wrong time sources for different jobs

**Severity: High.** It is the root cause of most real cases below (5 to 9). Code review does not catch it, because the wrong call looks almost the same as the right one.

**Pre-condition:** C2 (nodes disagree on wall time (UTC)) is the main one. Also C3 (a wall clock jumps), when `SystemTime` is used for a TTL, and C4 (a machine or VM stops, and its clocks may not count it), when `Instant` is used for a lease.

For every job, a developer must answer three questions, and nothing in the
code helps them:

1. **Wall or monotonic?** A date to store, or "how much time passed"?
2. **Whose clock?** Our own, another machine's, or the database's? A time
   written by one machine must never be compared with another machine's clock.
3. **Does sleep count?** On Linux and macOS, `Instant` skips sleep (P3).

There are more than ten helpers (section 2.3), and nothing says which one fits
which job (section 2.5). They all compile and look almost the same:
`SystemTime::now() + ttl` and `Instant::now() + ttl` differ by one word but
use different kinds of time.

Real example: Kubernetes leaders compare another pod's clock with their own
(Case 6, Medium). The mini-chat Kubernetes leader decides
"the lease expired" by adding 15 s to `renewTime`, which another pod wrote from
**its** wall clock (UTC), and comparing it with **its own** wall clock (UTC).
That is the wrong answer to question 2. If one pod's clock is 20 s ahead, it
takes leadership at every attempt, and leader-only work (the upload reaper,
the orphan watchdog) runs on two pods again and again. Our Kubernetes cluster
plugin does the same job correctly: it measures the time since it **saw**
`renewTime` change on its own monotonic clock. Same job, same repository, two
different answers.

More examples in [Real cases in our code](#real-cases-in-our-code): the
account-management lease mixes two clocks (Case 5), the upload reaper can
delete an upload that is still running (Case 7), service discovery loses all
instances after a clock jump (Case 8), other expiry times stored from this
machine's wall clock (Case 9).

### P3. std::time::Instant works differently on Linux, macOS and Windows

**Severity: High.** On edge devices and laptops, which sleep, it gives two leaders after every sleep (see `Instant` behaves differently on Linux, macOS and Windows (Case 2), and leader election can have two leaders after a pause (Case 3)). **Medium in a data center:** servers do not sleep, but VMs freeze for 10–60 s during storage or network incidents, often many VMs at once.

**Pre-condition:** C4 (a machine or VM stops, and its clocks may not count it).

Rust's `Instant` promises only that it never goes back. Each OS uses its own
clock for it (section 2.1), and Tokio's `Instant` wraps it:

- Linux and macOS: the clock **stops** during lid close, suspend and some VM
  pauses.
- Windows: the clock **keeps counting** during sleep.

Rust once switched Linux to a clock that counts sleep and undid it, so this
will not change.

Example: a worker holds a 15-second lease, then the machine sleeps 5 minutes.
On Windows, the lease has expired on wake-up, which is correct. On Linux and
macOS, it still has most of its 15 seconds, so the worker keeps acting as
leader while another worker took over 4 minutes ago. CI runs on Linux servers
that never sleep, so tests never see it. See `Instant` behaves differently on
Linux, macOS and Windows (Case 2).

**In a data center: VM freezes.** A Linux VM can stop for 10–60 seconds while
the hypervisor waits for distributed storage, during a network incident, during
live migration to another host, or while a snapshot is taken. What the VM sees
depends on how it was stopped:

| How the VM stopped | Examples | What the VM's clocks show after it resumes |
| --- | --- | --- |
| The VM keeps running, but our process can't run | Host overloaded (CPU steal), process blocked on a hung disk or network file system, container paused, cgroup CPU limits | All clocks counted the freeze. `Instant` is correct |
| The hypervisor stops the whole VM | KVM/QEMU pause on a storage error (common with Ceph or iSCSI in OpenStack and Proxmox), the stop phase of live migration, snapshot save and restore | On KVM/QEMU the guest clocks are frozen too and **do not count the pause**: `CLOCK_MONOTONIC`, `CLOCK_BOOTTIME` and the wall clock. VMware and Hyper-V behave differently. Public clouds keep live migration pauses short, usually under 1 second |

What can go wrong in Gears, with a 15-second lease and a 30-second freeze:

1. **Two leaders.** The paused node's lease is in Redis, the database or
   Kubernetes, whose clocks kept running. The lease expires there after 15 s,
   and another node takes over. On resume, in the second kind of freeze, the
   paused node's `Instant` deadline still has its full 15 seconds left. It keeps
   doing leader-only work for up to 15 s more, next to the new leader (see leader election can have two
   leaders after a pause (Case 3), and Kubernetes leaders compare another
   pod's clock with their own (Case 6)).
2. **Stale writes, in both kinds of freeze.** A worker checked "my lease is
   valid", then froze, then wrote. Its clocks may be correct, but the check is
   30 s old. Without a fence, the write lands after another worker took the job
   (P11).
3. **Many timers fire at once.** In the first kind of freeze, every timer
   that came due during the freeze fires at once: heartbeats, retries,
   reconnects. A storage incident freezes many VMs at once, so they all
   reconnect at the same moment.
4. **The wall clock is behind.** In the second kind of freeze, the guest wall
   clock is 30 s behind after resume, until NTP fixes it. chrony slews such an
   offset over several minutes unless it is set to step. Timestamps written in
   that time are 30 s old (see the account-management lease mixes two clocks
   (Case 5), and the upload reaper can delete an upload that is still running
   (Case 7)), and peers may see this node's
   heartbeats as old.
5. **Other servers already gave up on us.** Redis, Kafka and database sessions
   time out on the server side. Clients that do not check before acting keep
   working as if they still own the session, until their next request fails.

A clock that counts sleep fixes the first kind of freeze, but not the second:
the guest kernel never knew it was stopped. Section 4.6.4 describes how the
proposal handles it.

### P4. JWT and TLS checks trust a wrong OS clock

**Severity: High.** On edge devices it is a security hole: expired or stolen tokens work again (see token checks accept expired tokens when the clock is wrong (Case 4)). Low in a data center with working NTP.

**Pre-condition:** C1 (a node's wall time (UTC) is not real UTC).

JWT and TLS libraries read the OS clock directly.

Example: an edge device's clock is a year behind because it was restored from
a backup. It accepts tokens that
expired months ago, and certificates that were revoked by expiry. If the clock
is ahead, it rejects valid tokens. And it cannot sync its clock over TLS,
because TLS itself needs a correct clock.

### P5. No single time source and no check that nodes agree

**Severity: High.** It turns every clock problem into a silent one. A node with a wrong clock is found only after it breaks leases or data, and then only by searching logs.

**Pre-condition:** C1 (a node's wall time (UTC) is not real UTC) or C2 (nodes disagree on wall time (UTC)), on any node, without anyone noticing.

Gears has no single source that says "this is the right time". Each node
follows its own host clock, or whatever source it reached last. No node
compares its wall clock with the others, and no metric or alert shows how far
apart they are.

Example: one node's NTP stopped a week ago, and its clock is now 30 seconds
ahead. Nothing reports it. We find out only when that node takes over leases
too early or writes timestamps "from the future", and then we must search the
logs to find which node it was.

### P6. Clocks on different machines can be far apart

**Severity: Medium.** Harm needs a clock minutes off, so NTP must already be broken. Common on edge devices, rare in a data center. The harm shows through P2 and P5.

**Pre-condition:** C2 (nodes disagree on wall time (UTC)), and code compares times written by different nodes.

In our data centers, NTP usually keeps hosts within milliseconds. Section 2.6
(C1 and C2) lists how nodes still end up apart; edge devices are the worst
case.

Example: machine A writes "last seen at 10:00:00". Machine B's clock is 2
minutes ahead, so B thinks A is dead and takes over its work.

### P7. Wall clock jumps break timeouts and expiry

**Severity: Medium.** Jumps are rare after boot in a data center, but happen at container start, after VM restore and on Windows. Harm is limited where code already uses monotonic time.

**Pre-condition:** C3 (a wall clock jumps), and code uses wall time to measure a duration.

Section 2.6 (C3) lists how jumps happen.

Example: a timeout computed as "wall time + 30 s" ends at once after a forward
jump, or an hour late after a backward jump. Data deleted "after 30 days" is
deleted a day early after a 1-day forward jump.

### P8. "Synced" processes can still be minutes apart

**Severity: Medium.** Needs two sources that disagree, for example a time server and a database minutes apart. Rare, but nothing detects it.

**Pre-condition:** C2 (nodes disagree on wall time (UTC)), where the "nodes" are time sources: the time server, the database server and the host clock.

The time server, the database and each host's OS clock are all "correct" in
their own view. Database functions also differ: PostgreSQL `now()` is the
start of the transaction; MySQL `NOW()` uses the session time zone. About 40
files use database clock defaults in their schemas.

Example: process A syncs with the time server. Process B loses it and syncs
with its database, whose clock is 2 minutes ahead. Both answer within 2 ms, so
both look precise and both say "synced". They are 2 minutes apart.
**Precision tells you how well you read your source. It says nothing about
whether two sources agree.**

### P9. A wrong time from the time source spreads to all nodes

**Severity: Medium.** Rare, but the harm can be data loss on every node at once. Today each node follows its own NTP, so a bad NTP server spreads the same way.

**Pre-condition:** C1 (a node's wall time (UTC) is not real UTC) or C3 (a wall clock jumps), on the machine that is the time source.

Every node follows the time source. If the source itself gives a wrong time,
nothing stops the nodes from following it.

How it happens: the time source's host clock jumps a day ahead (a bad NTP
server, a VM restored from an old snapshot, a person changing the date), or a
bug in the time server returns a wrong time.

Example:

1. At 10:00 the time source starts to say "tomorrow, 10:00".
2. Every node accepts it within one sync interval.
3. The retention job on each node now thinks every row is one day older. It
   deletes data that should be kept for one more day.
4. Lease rows look one day old, so nodes take over each other's jobs.
5. An operator fixes the source at 10:30. The data is already gone.

A node that restarts during the incident is even worse off: it has no earlier
time to compare with, so it trusts the wrong time at once.

### P10. Code can't tell if the time is wrong

**Severity: Medium.** Code can't choose to wait or to refuse. On its own it causes no harm, but it makes P4 and P6 worse.

**Pre-condition:** C1, C2 or C3, at the moment code makes a decision that can't be undone.

Every helper returns a time and never says how good it is.

Example: a device boots in 1970 and runs its retention job. Nothing tells the
job that its clock is wrong, so it does its work with that clock.

### P11. Time can be old when it is stored

**Severity: Low.** Needs a long stall between reading and writing. The harm is a stored time that is too old, usually by seconds.

**Pre-condition:** C5 (a process stalls while its clocks keep running). Also C4 (a machine or VM stops, and its clocks may not count it).

A process reads the time, then waits: for a database connection, for a busy
runtime, for a lock, or because the machine slept. Then it writes the old time
as "now".

Example: a worker reads the time, waits 10 minutes for a connection, then
writes `renewed_at`. The database answers in 5 ms, so every database timeout is
met, but the stored time is 10 minutes old. No timeout can catch this.

### P12. DST breaks local time and calendar intervals

**Severity: Low.** Our code has no local time reads today. It is a risk for new code, not a current bug.

**Pre-condition:** C6 (local time rules change), and code uses local time in logic.

PostgreSQL's `INTERVAL '1 day'` follows the session time zone and can last 23
or 25 hours. A job planned in local time can be skipped or run twice when DST
changes. Our code has no local time reads today, but nothing prevents them.

### Real cases in our code

These cases come from the current code. Each one works in normal tests,
because tests run on one machine with a correct clock and no sleep. The bugs
appear only in production, when clocks differ, jump or stop.

**How we rate severity.** We rate what really happens in our deployments, not
the worst case on paper:

- **High:** data loss, a security hole, or work done twice, under conditions
  that really happen (an edge device with a wrong clock, a laptop that sleeps).
- **Medium:** the same kind of harm, but only when something else is already
  broken (NTP down, a clock minutes off), or the harm is limited and recovers by
  itself.
- **Low:** slow or flaky tests, delays, or small harm that fixes itself within
  one TTL.

| Case | Where | Severity |
| --- | --- | --- |
| 1 | e2e tests cannot test time-driven behavior | High |
| 2 | `Instant` behaves differently on each OS | High on edge devices and laptops, Medium in a data center |
| 3 | Leader election in the cluster Gear | High on edge devices, Medium in a data center |
| 4 | Token checks | High on edge devices, Low in a data center |
| 5 | account-management lease | Medium (High if the protected job is not safe to run twice) |
| 6 | mini-chat and chat-engine Kubernetes leader | Medium |
| 7 | mini-chat upload reaper | Medium |
| 8 | Service discovery | Medium |
| 9 | Other stored expiry times | Low |
| 10 | MySQL time is UTC only because of a driver default | Low |

**Case 1. e2e tests cannot test time-driven behavior**
(P1)

- **Severity: High. A whole class of tests is missing: tests of behavior that
  depends on time passing, across processes. What happens exactly at expiry,
  after a wall clock jump, after machine sleep, or after 30 days is never
  tested end to end. Bugs such as two leaders after a pause (Case 3) or a
  reaper that deletes a running upload (Case 7) pass every test today.**
- What the tests do today: most real sleeps in e2e tests are short polls
  (0.1–1 s) that wait for asynchronous work to finish. They are not the
  problem, and the proposal does not remove them. Only a few sleeps wait for a
  timer in real time, for example a reaper interval, a circuit breaker's
  half-open wait or a rate limiter refill. Tests for longer timers are not
  written at all.
- What goes wrong: a 90-second lease takeover needs a 90-second test. A
  30-day retention rule cannot be tested end to end.
- Real impact: timeout, lease, expiry and retention logic is never tested as a
  whole system.
- How the proposal fixes it: it makes a new class of tests possible. One move
  operation moves wall time, elapsed time or both, in every process, through
  the time server (section 4.13). A test can jump past a lease, a TTL or 30
  days in seconds. Polls for asynchronous work stay as they are.

**Case 2. `std::time::Instant` behaves differently on Linux, macOS and
Windows**
(many Gears and libraries; P3)

- **Severity: High on edge devices and laptops, which sleep. Medium in a data
  center, where VMs freeze for 10–60 s during storage or network incidents
  (P3).**
- What the code does: Rust's `Instant` (and Tokio's `Instant`, which wraps it)
  uses a different OS clock on each platform (section 2.1):
  - Linux: `CLOCK_MONOTONIC` (Monotonic, skips sleep).
  - macOS: `CLOCK_UPTIME_RAW` (Monotonic, skips sleep).
  - Windows: `QueryPerformanceCounter` (Monotonic, counts sleep).

  The Rust documentation says this on purpose: `Instant` promises only that it
  never goes back, not how it treats sleep. Rust once tried to switch Linux to
  `CLOCK_BOOTTIME` and undid it. So this will not change.
- Where we use it for real-world deadlines:
  - Leader election local deadlines: the cluster Gear
    ([leader.rs:245](../../../gears/system/cluster/cluster/src/defaults/leader.rs#L245)),
    the cluster SDK
    ([leader.rs:222](../../../gears/system/cluster/cluster-sdk/src/client/backends/leader.rs#L222)),
    and the Kubernetes plugin
    ([leader/mod.rs:797](../../../gears/system/cluster/plugins/k8s-cluster-plugin/src/leader/mod.rs#L797)).
  - The Redis lock wait budget
    ([lock/mod.rs:837](../../../gears/system/cluster/plugins/redis-cluster-plugin/src/lock/mod.rs#L837)).
  - chat-engine plugin call deadlines
    ([message_service.rs:475](../../../gears/chat-engine/chat-engine/src/domain/service/message_service.rs#L475)).
  - About 240 non-test files call `Instant::now()`. Most measure durations or
    short timeouts, where this does not matter.
- What goes wrong: the same Gear, built from the same code, behaves
  differently on each OS. A 15-second leader lease, then a 5-minute sleep:
  - On Windows, the lease has expired on wake-up. The node stops leader work.
    This is correct.
  - On Linux and macOS, the lease still has most of its 15 seconds. The node
    keeps working as leader, while another node took over 4 minutes ago. Two
    leaders.
- Why tests do not catch it: CI runs on Linux servers that never sleep. A
  developer on macOS closes the lid during a local cluster run and sees a
  "random" failure that cannot be reproduced.
- Real impact: on edge devices (Linux, often suspended to save power) leader-only
  work runs twice after every sleep. In a data center, the same happens after a
  VM freeze of 10–60 s, which on KVM/QEMU the guest's clocks do not count (P3).
- How the proposal fixes it: one elapsed clock that counts sleep on every OS
  (section 4.6.1). Each OS gives the sleep time in its own way, so code sees the
  same result everywhere (section 4.6.4). `std::time::Instant` and
  `tokio::time::Instant` fail the lint outside the time crates (section 4.14.2).

**Case 3. Leader election can have two leaders after a pause**
(cluster; P3, P11)

- **Severity: Medium in a data center: the round-trip gap is milliseconds, and servers rarely sleep. High on edge devices and laptops, which do sleep: two leaders for up to one TTL after every sleep.**
- What the code does:
  - After `try_acquire` returns, the leader sets its deadline to
    `tokio::time::Instant::now() + ttl`
    ([leader.rs:245](../../../gears/system/cluster/cluster/src/defaults/leader.rs#L245)).
  - With the Redis plugin, Redis starts the same TTL when it runs the `SET`
    command (`PX`), which is earlier.
- What goes wrong:
  - The local deadline starts after the reply, so it ends later than the Redis
    key by the round-trip time. If the reply took 2 seconds, there are 2
    seconds in which another node can win the key and both act as leader.
  - Tokio's clock (monotonic, not wall time) skips machine sleep on Linux and macOS. An edge device or a
    laptop sleeps for 5 minutes. On wake-up, its deadline still has most of the
    TTL left, but the Redis key expired long ago and another node is leader.
    Both act as leader until the next renewal fails. For paused VMs this
    depends on the hypervisor.
- Real impact: singleton work runs twice: double scheduling, double cleanup,
  conflicting writes. Only fences can prevent damage.
- How the proposal fixes it: the local lease is measured from the moment the
  request was **sent** (section 4.11.4), on one elapsed clock that **counts
  sleep** (section 4.6.1). Waiters are woken after a wake-up, and fences protect
  writes (section 4.11.5).

**Case 4. Token checks accept expired tokens when the clock is wrong**
(toolkit-auth; P4)

- **Severity: High on edge devices: a restored backup or a dead clock battery is common there, and the result is a security hole. Low in a data center with working NTP.**
- What the code does: our claim check reads `OffsetDateTime::now_utc()`
  ([validation.rs:95](../../../libs/toolkit-auth/src/validation.rs#L95)).
  jsonwebtoken checks `exp` with the same OS wall clock (UTC).
- What goes wrong: an edge device restored from a backup has a wall clock (UTC) a year
  behind. A token that expired months ago passes both checks. If the clock is
  ahead, every valid token is rejected.
- Real impact: a stolen old token works again. Or the device cannot call any
  service.
- How the proposal fixes it: checks use security time (section 4.10): the OS
  clock only if it is NTP-synced, otherwise fresh Gears time from a UTC-synced
  authority, otherwise the check fails safely.

**Case 5. The account-management lease mixes two clocks**
(account-management; P2, P6)

- **Severity: Medium. It needs a worker clock more than one TTL away from the database clock. If the protected job is not safe to run twice, it is High.**
- What the code does:
  - A new lease gets `locked_until` = **the worker's** wall clock (UTC) + TTL
    ([manager.rs:100](../../../gears/system/account-management/account-management/src/infra/lease/manager.rs#L100)).
  - Taking over an expired lease checks `locked_until < NOW()`, the
    **database's** wall clock (UTC: PostgreSQL `NOW()` returns `timestamptz`,
    SQLite `datetime('now')` is UTC)
    ([manager.rs:193](../../../gears/system/account-management/account-management/src/infra/lease/manager.rs#L193)).
- What goes wrong: if worker A's wall clock (UTC) is behind the database's by more than the
  TTL, A's new lease is already expired in the database's view. Worker B takes
  it over while A is still working. If A's wall clock (UTC) is ahead, the lease lives
  longer than intended, and takeover after a crash is late by the skew. The
  code comment says drift "can only shorten our own lease"; the second case
  shows it can also make it longer.
- Real impact: the job that the lease protects can run twice at the same time,
  or wait too long after a crash.
- How the proposal fixes it: a database-time protocol uses the database clock
  for **every** step: claim, renew and take over, with a claim id and a fence
  (sections 4.11.3 and 4.11.4). Mixing clocks in one table is not allowed.

**Case 6. The mini-chat and chat-engine Kubernetes leaders compare another
pod's clock with their own**
(mini-chat, chat-engine; P2, P6)

- **Severity: Medium. It needs pod clocks more than one lease (15 s) apart,
  which means node NTP is broken. Each lost leadership is short, but it can
  repeat without end.**
- What the code does:
  - The leader writes `renewTime` from **its own** wall clock (UTC)
    ([k8s_lease.rs:242](../../../gears/mini-chat/mini-chat/src/infra/leader/k8s_lease.rs#L242)).
  - Another pod decides "the lease expired" as `renewTime + 15 s < ` **its
    own** wall clock (UTC)
    ([k8s_lease.rs:556](../../../gears/mini-chat/mini-chat/src/infra/leader/k8s_lease.rs#L556)).
    chat-engine has a copy of the same code.
- What goes wrong:
  - Pod B's wall clock (UTC) is 20 s ahead of the leader's. To B, every lease
    the leader writes is already expired, so B takes leadership at every
    attempt. The leader finds out only at its next renewal (2 s later).
    Leadership moves back and forth all the time.
  - Pod B's wall clock (UTC) is 10 minutes behind. When the leader crashes, B
    takes over 10 minutes late.
- Real impact: leader-only background work (for example the orphan watchdog)
  runs on two pods at once for short periods, again and again, or stops for
  minutes after a crash.
- How the proposal fixes it: expiry of another pod's lease is measured on
  **our** elapsed clock, from when we first saw the `renewTime` value, as
  Kubernetes' own client and our cluster plugin already do (section 4.11.4).
  Comparing a stored wall time from another machine with our own wall clock
  fails the lint (section 4.14.2).

**Case 7. The upload reaper can delete an upload that is still running**
(mini-chat; P2, P6)

- **Severity: Medium. It needs two nodes more than 5 minutes apart, so NTP must already be broken. The user loses only an upload in progress and can retry.**
- What the code does:
  - The node that handles an upload writes `updated_at` from **its own** wall clock (UTC)
    ([attachment_repo.rs:123](../../../gears/mini-chat/mini-chat/src/infra/db/repo/attachment_repo.rs#L123)).
  - The reaper, on the leader pod, computes "stale" as **its own** wall clock (UTC) minus 300 s
    ([upload_reaper.rs:113](../../../gears/mini-chat/mini-chat/src/infra/workers/upload_reaper.rs#L113))
    and compares it with `updated_at` in SQL
    ([attachment_repo.rs:53](../../../gears/mini-chat/mini-chat/src/infra/db/repo/attachment_repo.rs#L53)).
- What goes wrong: node A's wall clock (UTC) is 6 minutes behind node B's. A row that A
  wrote a second ago looks 6 minutes old to the reaper on B. B deletes it.
- Real impact: users' uploads fail at random, and only those handled by one
  node. Nothing in the logs points to a clock. In the other direction (A
  ahead), stale uploads are kept too long and waste storage.
- How the proposal fixes it: the protocol declares **one** clock (section 4.11.3). Either both times come from the database clock through `toolkit-db`
  helpers, or both come from trusted Gears time with a `2 × max_error` margin.
  The direct `now_utc()` calls fail the lint (section 4.14.2).

**Case 8. Service discovery loses all instances after a clock jump**
(service-discovery; P2, P7)

- **Severity: Medium. Clock jumps larger than the TTL are rare in a data center but happen at container start and on edge devices. It fixes itself after the next heartbeats.**
- What the code does: the in-memory registry stores each lease as
  `SystemTime::now() + ttl`, the OS wall clock (UTC)
  ([directory_backend.rs:343](../../../gears/system/service-discovery/src/directory_backend.rs#L343))
  and lists only records whose expiry is later than `SystemTime::now()`
  ([directory_backend.rs:403](../../../gears/system/service-discovery/src/directory_backend.rs#L403)).
- What goes wrong:
  - The OS wall clock (UTC) jumps forward by more than the TTL, for example when chrony
    corrects a container's clock at start. Every record expires at once.
  - The OS wall clock (UTC) jumps back by an hour. Dead instances stay listed for an extra
    hour.
- Real impact: forward jump: callers find no instances, and requests fail until
  every instance sends its next heartbeat. Backward jump: requests go to dead
  replicas and time out.
- How the proposal fixes it: a local TTL is elapsed time (sections 2.5 and 4.6.1), which a wall clock jump cannot move. `SystemTime::now` fails the lint
  (section 4.14.2).

**Case 9. Other expiry times stored from this machine's wall clock (UTC)**
(file-storage, settings-service, chat-engine; P6)

- **Severity: Low. The TTLs are minutes to hours, so normal skew moves the
  expiry by a small part of it.**
- What the code does: an expiry is computed as `OffsetDateTime::now_utc() +
  TTL` on one node, the wall clock (UTC), stored, and later compared with
  another node's wall clock (UTC). Examples: multipart upload sessions
  ([multipart_service.rs:829](../../../gears/file-storage/file-storage/src/domain/multipart_service.rs#L829)),
  pending secrets
  ([service.rs:800](../../../gears/settings-service/settings-service/src/domain/writes/service.rs#L800)),
  the stream resume buffer
  ([message_service.rs:1390](../../../gears/chat-engine/chat-engine/src/domain/service/message_service.rs#L1390)).
- What goes wrong: with skew between nodes, an item expires early or late by
  the size of the skew.
- Real impact: small in a data center. On a node with a badly wrong clock, an
  upload session or a pending secret can expire at once.
- How the proposal fixes it: stored expiry uses Gears time (section 4.9.4), so
  all nodes read the same clock within a known bound.

**Case 10. MySQL time is UTC only because of a driver default**
(toolkit-db outbox, event-broker; P12)

- **Severity: Low. It is correct today. It breaks only if someone changes one
  connection setting.**
- What the code does:
  - The outbox dead-letter queue uses `CURRENT_TIMESTAMP(6)` on MySQL for
    `deadline`, `failed_at` and `completed_at`
    ([dead_letter.rs:764](../../../libs/toolkit-db/src/outbox/dead_letter.rs#L764)).
  - The event-broker producer table on MySQL has
    `DATETIME(6) DEFAULT CURRENT_TIMESTAMP(6)`
    ([migrations.rs:61](../../../gears/system/event-broker/event-broker-sdk/src/producer/migrations.rs#L61)).
  - Both are Wall, local: MySQL gives them in the **session time zone**. They
    are UTC only because the sqlx driver sets the session to `+00:00` by
    default. `toolkit-db` lets a deployment change this with the `timezone`
    connection option
    ([options.rs:609](../../../libs/toolkit-db/src/options.rs#L609)).
- What goes wrong if the option is set to `none` or to a zone with DST:
  - The `DATETIME` columns store local time with no zone, and Rust reads them
    back as UTC, off by the zone's offset.
  - At the end of DST, local time repeats one hour. A dead-letter `deadline`
    compared with `CURRENT_TIMESTAMP(6)` in that hour can look not yet reached
    for up to one more hour, so stuck rows wait an hour longer.
- Real impact: none today. This is the only place where Wall, local can enter
  our code. No Rust code and no e2e test reads local time.
- How the proposal fixes it: database helpers use `UTC_TIMESTAMP(6)` on MySQL
  (section 2.3), `toolkit-db` always sets the session to UTC, and new
  `DATETIME` defaults fail the schema lint (section 4.14.2).

**For contrast: a module that does it right.** The Kubernetes plugin writes
`renewTime` only for readers and never uses it to decide expiry
([lock/mod.rs:1297](../../../gears/system/cluster/plugins/k8s-cluster-plugin/src/lock/mod.rs#L1297)),
like Kubernetes' own client. So the same repository has correct and incorrect
code side by side. Today, correct code depends on each team knowing the rules.
The proposal makes the correct way the only way: one API (section 4.14.1), separate
types (section 4.14.3), lints (section 4.14.2) and declared database clocks (section 4.11.3).

**What the proposal does not catch.** An e2e test moves time for the whole
deployment, not for one node. So these cases cannot be reproduced in e2e by
making one node's clock wrong: the account-management lease mixes two clocks
(Case 5), Kubernetes leaders compare another pod's clock with their own
(Case 6), the upload reaper can delete an upload that is still running
(Case 7), and other expiry times stored from this machine's wall clock
(Case 9). They are prevented by the rules above, and by
the simulated cluster tests of the time engine (section 4.5.3).

### Where the proposal solves each problem

| Problem | Solved in |
| --- | --- |
| P1. e2e tests can't control timers (except Tokio) | One move operation (section 4.13) and the elapsed clock (section 4.6) |
| P2. Mix or use of wrong time sources for different jobs | One API and banned helpers (section 4.14) |
| P3. std::time::Instant works differently on Linux, macOS and Windows | One elapsed clock that counts sleep (section 4.6.1) |
| P4. JWT and TLS checks trust a wrong OS clock | Security time (section 4.10) |
| P5. No single time source and no check that nodes agree | One authority per domain (section 4.7.2); every node reports its offset, uncertainty and authority to the time server; witnesses raise alerts (section 4.7.9) |
| P6. Clocks on different machines can be far apart | One time authority and honest agreement (section 4.7) |
| P7. Wall clock jumps break timeouts and expiry | Elapsed time for waits (section 4.6); confirmation of unexpected changes (section 4.8) |
| P8. "Synced" processes can still be minutes apart | One authority (section 4.7.2); each database protocol declares its clock (section 4.11.3) |
| P9. A wrong time from the time source spreads to all nodes | Confirmation and settling (section 4.8) |
| P10. Code can't tell if the time is wrong | Trust levels (sections 4.7.8 and 4.9) |
| P11. Time can be old when it is stored | Snapshots (section 4.9.2) and fences (section 4.11.4) |
| P12. DST breaks local time and calendar intervals | UTC only, and one helper for local time rules (section 4.12) |

Section 4.1.2 lists the requirements that come from these problems.

## 4. Proposal

### 4.1 Requirements

#### 4.1.1 Priorities

When ideas conflict, these win:

- A simple API, and one import for normal Gear code.
- Low cost in production.
- Works on managed infrastructure and on unreliable edge devices.
- Practical distributed tests.
- Step-by-step migration.
- Little extra infrastructure.

Gears is an application platform, not a distributed database. We prefer a
clearly written limitation to new infrastructure.

#### 4.1.2 What we want to build

| # | Requirement | Problems | Section |
| --- | --- | --- | --- |
| R1 | **One time state per process.** Every process has one time state. All toolkit libraries and Gears read it. | All | 4.5 |
| R2 | **One API, no other time sources.** Gear code gets wall time, elapsed time and every wait from one import. Clippy and Dylint ban the rest. | P2 | 4.14 |
| R3 | **The same elapsed time on every OS.** Elapsed time counts machine sleep on Linux, macOS and Windows. | P3 | 4.6 |
| R4 | **Safe from wall clock jumps and daylight saving time.** Waits and expiry use elapsed time. Everything stored or compared is UTC. | P7, P12 | 4.6, 4.12 |
| R5 | **One time authority per domain, and every node is visible.** Every process follows the same one authority. Each node reports how far it is from it, and an alert names a node that is off. | P5, P8 | 4.7 |
| R6 | **Honest agreement.** We promise a bound between two processes only when we can prove it. When we cannot, code knows it and avoids decisions that need it. | P6, P10 | 4.7.7 |
| R7 | **Every reading says how far it can be trusted.** Each operation asks for the level it needs, and the API refuses the rest. A reading that is too old is read again. | P10, P11 | 4.9 |
| R8 | **Bad corrections do not cause damage.** An unexpected change of the authority's time is confirmed before anyone follows it. A restart does not skip the safety rules. Recovery takes minutes, not days. | P7, P9 | 4.8 |
| R9 | **Losing time sync never makes security checks weaker.** JWT and TLS checks use time close to real UTC, or fail safely. | P4 | 4.10 |
| R10 | **One clock per shared-row protocol, and fenced writes.** A table's time columns use one clock. Only the current owner of a job can write its results. | P2, P6, P11 | 4.11 |
| R11 | **Tests can move time.** Wall time, elapsed time or both, in one process or in a whole deployment, with one API. | P1 | 4.13 |
| R12 | **Using the wrong kind of time is hard.** Types and lints catch mistakes when the code is built. | P2 | 4.14 |
| R13 | **Simple for developers.** Normal Gear code needs `now()`, `trusted_now()` and the elapsed waits. The rest is inside toolkit helpers. | — | 4.4 |

#### 4.1.3 Non-goals

- Exact UTC. We are as accurate as our authority's host, no more.
- Consensus, quorum time, or several required time servers.
- A custom async runtime, or a deterministic scheduler for distributed tests.
- Setting the operating system's clock.
- Calendars and time zones beyond display and one helper (section 4.12).

### 4.2 Decisions

Each decision below becomes one ADR. The ADRs in this folder today were
written before this document; we rewrite them to match it. The section column
shows where this document explains the decision and the options we rejected.

| # | Question | Decision | Section |
| --- | --- | --- | --- |
| D1 | Where does the time state live? | One time state per process, read directly by all code. The offline policy belongs to each Gear | 4.5 |
| D2 | Which clock measures elapsed time? | One elapsed clock that counts machine sleep, for every wait, timeout, lease and TTL | 4.6 |
| D3 | Who decides what time it is? | Exactly one time authority per coordination domain: the time server (default), the database or host clocks. One domain per process. Other sources are only witnesses | 4.7 |
| D4 | How far can a reading be trusted? | One uncertainty formula, checked on every read. Three levels: trusted, fresh, settled | 4.7.5, 4.7.8 |
| D5 | How does a process follow corrections? | A plausibility check against its own uncertainty; then step, slew or conflict. Generations announce every jump | 4.8.2 to 4.8.4 |
| D6 | How do we stop a restart from skipping safety rules? | Settling belongs to the authority's timeline. The time server stores it on disk | 4.8.5 |
| D7 | How does the time server protect its own clock? | It waits for NTP at start, limits the speed of its time, and follows a host clock jump only after confirmation | 4.8.6 |
| D8 | What may each operation do? | `now()`, `trusted_now()` and `settled_now()`, each with its own type. Irreversible decisions use the earliest possible time | 4.9 |
| D9 | Which time do JWT and TLS checks use? | Security time: the NTP-synced OS clock, else fresh UTC-synced Gears time, else the check fails | 4.10 |
| D10 | Which clock do shared database rows use? | Each protocol declares Gears time or database time, once. An ownership protocol with a claim id and a fence | 4.11 |
| D11 | What about local time and DST? | UTC only. One helper for rules written in local time | 4.12 |
| D12 | How do tests move time? | One move operation for wall time, elapsed time or both, through the time server in test mode, with three guards against use in production | 4.13 |
| D13 | How do we keep other time sources out? | One import for Gear code; Clippy, Dylint and cargo-deny rules; types that cannot be mixed | 4.14 |
| D14 | Which crate holds what? | `toolkit-time`, `time-server-sdk`, `time-server`, plus helpers in `toolkit-db` and `toolkit-auth` | 4.3.4 |

### 4.3 Design overview

#### 4.3.1 The big picture

Every process has **one time state**. It holds two clocks: an **estimate of
wall time** and an **elapsed clock**. A **sync engine** keeps the wall estimate
close to the domain's one **time authority**. All code reads both clocks
through **one API**.

```text
             ┌──────────── time authority (one per domain) ────────────┐
             │  time server (default)  │  database  │  host clocks (NTP) │
             └────────────────────────────▲────────────────────────────┘
                                          │ samples: time, uncertainty,
                                          │ generation, settling
┌──────────────────── process ────────────┼───────────────────────────────┐
│                                         │                               │
│  sync engine ───────────────────────────┘    witnesses (database,       │
│      │ corrects                              OS clock): alerts only     │
│      ▼                                                                  │
│  process time state                                                     │
│    wall estimate + uncertainty + trust level + generations              │
│    elapsed clock = Tokio's clock + machine sleep + test offset          │
│      ▲                                                                  │
│      │ reads                                                            │
│  time API: now, trusted_now, settled_now / sleep, timeout, Deadline     │
│      ▲                                                                  │
│      │                                                                  │
│  Gears and toolkit libraries (toolkit-db, toolkit-auth, HTTP, ...)      │
└─────────────────────────────────────────────────────────────────────────┘
```

| Part | What it does | Section |
| --- | --- | --- |
| Time authority | The one clock the domain follows. Answers samples | 4.7 |
| Time server | A small Gear, the normal authority. Signs its answers, protects its own clock, stores settling, shows all nodes in one place, moves time in test mode | 4.7.10, 4.8.6 |
| Sync engine | Runs in every process. Takes samples, checks them, corrects the wall estimate, reads witnesses, reports to the time server | 4.7, 4.8 |
| Process time state | The wall estimate, its uncertainty and trust level, the generations, the authority's metadata and the test offsets | 4.5 |
| Elapsed clock | Counts machine sleep on every OS, and follows test moves | 4.6 |
| Time API | Wall time reads at three trust levels; elapsed waits and deadlines | 4.9, 4.4 |
| Toolkit helpers | SQL time and leases (`toolkit-db`), security time (`toolkit-auth`, TLS), retries and rate limiters | 4.10, 4.11 |
| Lints and types | Keep other time sources out, and stop wall and elapsed time from being mixed | 4.14 |

#### 4.3.2 Two clocks in every process

Section 2.2 explains wall time and elapsed time. In the proposal they work like
this:

| | **Wall time** (`GearsTime`) | **Elapsed time** (`Instant`, `Duration`) |
| --- | --- | --- |
| Comes from | The authority, through the sync engine. Between samples it moves with the elapsed clock | Tokio's clock + machine sleep + test offset (section 4.6.1) |
| Counts machine sleep | Yes | Yes, on every OS |
| Can go backward? | Only when a generation changes, and always announced (section 4.8.4) | Never |
| Moved by tests | Forward or back | Forward only |
| Has a trust level | Yes: trusted, fresh, settled (section 4.7.8) | Not needed: it is valid inside its own process |
| Daylight saving time | No effect (UTC) | No effect |

`Stopwatch` measures real time for metrics. Tests do not move it, because
metrics must not lie. Code never uses it for decisions.

#### 4.3.3 How a reading is made

1. The sync engine asks the authority for a sample once per sync interval
   (64 s, section 4.15).
2. It checks that the sample fits its own estimate (section 4.8.2). Then it
   steps the estimate, slews it, or reports a conflict (section 4.8.3).
3. Between samples, the wall estimate moves with the elapsed clock. Its
   uncertainty grows with the possible drift (section 4.7.5).
4. Every read computes the uncertainty and the trust level at that moment.
   `trusted_now()` and `settled_now()` return an error when the level is not
   reached.
5. Every reading carries the authority's identity, the local and authority
   generations and the test epoch, so code can tell whether two readings can be
   compared.

#### 4.3.4 Crates and layers

| Crate | Holds | Depends on |
| --- | --- | --- |
| `toolkit-time` | Values, pure functions (uncertainty, plausibility, corrections), the process time state, the elapsed clock, and the API: `now`, `trusted_now`, `settled_now`, `reading`, elapsed reads and waits, the move operation for unit tests | `tokio`, `time`, `serde` |
| `time-server-sdk` | The sync engine (authority, witnesses, holdover, conflicts, measured drift), signatures, the wake-up watcher, security time, simulated hosts, the time server contract, re-exports for Gear code | `toolkit-time`, ToolKit, crypto |
| `time-server` | The time server Gear: its own clock protection, the timeline record on disk, settling | `time-server-sdk` |
| `toolkit-db` | SQL helpers: Gears time as values, database time for declared protocols, lease helpers with authority generation | `toolkit-time` |
| `toolkit-auth`, TLS setup | Claim checks and certificate checks with security time | `toolkit-time` |

The offline policy lives in the Gear's configuration and the Gear runtime.

### 4.4 Usage examples

These sketches show how Gear code uses the API. The names are not final; the
ADRs fix them. Gear code imports everything from `time_server_sdk`
(section 4.14.1).

#### 4.4.1 Waits and timeouts

```rust
use time_server_sdk::{sleep, timeout, Deadline, Duration};

// Elapsed time: counts machine sleep, follows test moves,
// and a wall clock jump cannot change it.
let reply = timeout(Duration::from_secs(5), client.call(request)).await?;

let deadline = Deadline::after(Duration::from_secs(30));
while !deadline.is_expired() {
    if try_once().await? {
        break;
    }
    sleep(Duration::from_secs(1)).await;
}
```

After one hour of machine sleep, the deadline is expired on every OS, and the
`sleep` returns at once (section 4.6.2).

#### 4.4.2 Timestamps

```rust
use time_server_sdk::{now, trusted_now};

// Logs, metrics, display: the best estimate we have. Never fails.
tracing::info!(at = %now(), "import started");

// A value other machines will read: needs trusted time.
let created_at = trusted_now()?;
orders.insert(order_id, created_at).await?;
```

If the process has no trusted time, `trusted_now()` returns an error. The Gear
does not retry in a loop: its offline policy decides what to do
(section 4.9.3).

#### 4.4.3 Shared work and leases

```rust
// The lease table declares its clock once: database time (section 4.11.3).
let lease = jobs.claim(&job_id, Duration::from_secs(60)).await?;

// The local lease is measured on our elapsed clock from the moment
// the claim was sent. We check it right before each step.
while lease.is_valid() {
    let result = do_next_step().await?;
    // Checks the claim id in the same statement. A worker that lost
    // the job changes no row and stops.
    jobs.write_result(&lease, &result).await?;
}
```

#### 4.4.4 Irreversible decisions

```rust
use time_server_sdk::settled_now;

// Inside the retention helper. Fails while the process is in holdover,
// in a conflict, or while the authority is settling.
let now = settled_now()?;
let cutoff = now.earliest() - retention - grace;
rows.delete_observed_before(cutoff).await?;
```

Gear code normally calls the toolkit helper, not `settled_now()` itself
(section 4.9.1).

#### 4.4.5 Measuring our own work

```rust
use time_server_sdk::Stopwatch;

let watch = Stopwatch::start();
run_query().await?;
metrics.query_time.record(watch.elapsed()); // real time; tests do not move it
```

#### 4.4.6 Tests

Unit test, one process, paused Tokio time:

```rust
#[tokio::test(start_paused = true)]
async fn entry_expires_after_ttl() {
    let cache = Cache::new(Duration::from_secs(30));
    cache.put("key", 1);

    test_time::advance(Move::elapsed(Duration::from_secs(31))).await;

    assert!(cache.get("key").is_none());
}
```

End-to-end test, the whole deployment, run under nextest:

```rust
let time = TimeServerTestClient::connect(&deployment).await?;

// Moves wall time for every process, then waits until all of them
// acknowledge the new test epoch (section 4.13.2).
time.apply(Move::wall_shift(Duration::from_secs(31 * 24 * 3600))).await?;

eventually(|| async { api.find_upload(upload_id).await.is_none() }).await;
```

### 4.5 One time state per process

#### 4.5.1 State in the process, policy in the Gear

- **[Initial]** Every process has one time state: the wall estimate, its
  uncertainty and level, the generations, the authority's metadata, and the
  elapsed test offset. One sync engine feeds it.
- Toolkit libraries and Gears read it directly. No clock parameter is passed
  around.
- **Policy is not in the time state.** `trusted_now()` answers the same in
  every Gear of the process. The offline policy belongs to the Gear, which
  applies it when a read fails.
- **Unit tests** set a trusted or settled time with a test helper, so business
  logic can be tested without a sync engine.

#### 4.5.2 Five questions

1. **Two Gears with different policies; a shared library calls
   `trusted_now()`. Which policy applies?** None. The library gets trusted time
   or an error and returns the error to the Gear. That Gear's policy decides.
   Libraries that run background work for one Gear are created by that Gear and
   receive its policy.
2. **How can two simulated hosts in one process have different clocks?**
   Simulated clusters test only the time engine and the time server. Those two
   crates take an explicit host clock inside, so each host has its own.
3. **How does a task spawned by a simulated host keep its clock?** The engine
   and the server keep their host clock as a normal field. No hidden context.
4. **Two versions of `toolkit-time` in one binary; the SDK feeds only one.**
   The other copy stays untrusted, so `trusted_now()` fails there with a clear
   error instead of returning wrong time. One version per workspace
   (cargo-deny) prevents it.
5. **Can a library use the production clock in a simulated cluster by
   accident?** No. A simulated cluster switches the process state off, and any
   read of it panics with a clear message. Simulations use the time server's
   local client, not the HTTP stack, to keep this practical.

Rejected: passing a clock everywhere (too much change); task-local clocks
(tasks started with `tokio::spawn` do not inherit them and silently use the
process clock).

#### 4.5.3 Four ways to run

| | Production | Unit test | Simulated cluster | Distributed test (e2e) |
| --- | --- | --- | --- | --- |
| Processes | Many | One per test (nextest) | One | Many |
| Time state | Process-wide, fed by the sync engine | Process-wide, set by the test | **Off** (reads panic) | Process-wide, fed by the sync engine |
| Clocks | Real | Paused or real Tokio time | One explicit clock per simulated host, only inside the time crates | Real |
| Who moves time | Nobody (moves are refused) | The test | The test, through the in-process time server | The test, through the time server in test mode |
| What is tested | — | One component's logic | The sync protocol | The whole system |

```text
Production / e2e                     Simulated cluster (time crates only)
┌──────────── process ───────────┐    ┌──────────── one test process ─────────────┐
│ Gears + libraries              │    │ process time state: OFF (reads panic)     │
│      │ read                    │    │                                           │
│ process time state ◀── engine  │    │ host A: engine ─ clock A ┐                │
└────────────────────────│───────┘    │ host B: engine ─ clock B ├─▶ time server  │
                         ▼            │ host C: engine ─ clock C ┘   (clock S)    │
                   authority          └───────────────────────────────────────────┘
```

### 4.6 Elapsed time

This section covers decision D2: which clock measures elapsed time, and how it
behaves after machine sleep and in tests.

#### 4.6.1 One elapsed clock that counts machine sleep

**Decision [Initial]:** there is **one** elapsed clock, and it **counts machine
sleep**. Every elapsed API uses it: sleeps, timeouts, intervals, deadlines,
leases, TTL and rate limits. There is one public `Instant` type.

```text
elapsed time = Tokio's clock + time the machine slept + test offset
```

- Tokio's clock is the base, so paused Tokio time in unit tests still works.
- The operating system tells us how long the machine slept (section 4.6.4).
- The test offset is zero in production (section 4.13).
- After the machine wakes up, every waiting timer is woken so it can check the
  time again. We learn about the wake-up from the operating system where it
  tells us, otherwise by a small periodic check (section 4.15).
- Wall time is estimated from the same clock **without** the test offset, so
  moving elapsed time in a test does not move wall time.

**Why one clock.** A 30-second deadline is created. 5 seconds pass. The machine
sleeps for an hour, then wakes up.

- With a clock that skips sleep, the deadline has 25 seconds left.
- With a clock that counts sleep, the deadline expired long ago.

If `Deadline::is_expired()` used one clock and `Deadline::sleep()` the other,
the code would see "expired" while its wait sleeps 25 more seconds. With one
clock, every API gives the same answer.

**Why it counts sleep.** Leases, TTL and expiry are about time passing in the
real world. After an hour of sleep, a 30-second lease must be invalid. A timer
that fires right after wake-up is harmless: the connection it guarded is
usually dead anyway.

**Rejected:** two `Instant` types (one counts sleep, one does not); one
`Instant` holding both readings; timers that skip sleep plus special validity
types. All of them keep the "expired but still sleeping" problem or make
developers choose correctly every time.

**Cost:** every wait also listens for one process-wide "time changed" signal
(wake-up or test move). A future ADR measures this cost.

#### 4.6.2 What each elapsed API does after machine sleep

Same example: a 30-second deadline, 5 seconds pass, the machine sleeps one
hour, then wakes.

| API | After waking up |
| --- | --- |
| `sleep(30 s)` | Returns right after waking |
| `timeout(30 s, work)` | Returns "timed out" right after waking, unless the work finished first |
| `sleep_until(deadline)` | Returns right after waking |
| `interval(10 s)` | Fires once right after waking (missed ticks are skipped), then every 10 s |
| `Deadline::is_expired()` | `true` |
| `Deadline::sleep()` | Returns right after waking |
| HTTP request budget | Expired: the request is cancelled |
| Retry budget | Expired: no more retries |
| Cache TTL | Old entries are stale |
| `LocalLease` | Invalid: protected work stops; the worker must claim the job again |
| Rate limiting | Refilled, but never above its maximum |

Can an API say "expired" while its wait still sleeps? Only between the wake-up
and the moment we notice it (section 4.15). Every wait checks the clock again
when it wakes.

#### 4.6.3 Paused Tokio time, test offsets and real sleep together

| Situation | What happens |
| --- | --- |
| Unit test with paused Tokio time | Tokio's clock stands still until the test moves it, or until all tasks wait; then Tokio jumps to the next timer ("auto-advance"). Our waits are Tokio waits inside, so this works |
| The test offset grows | All waiters wake up, compute their remaining time again, and wait again |
| Both at once | They add up. The order does not matter |
| Real machine sleep during a paused test | Ignored, so the test gives the same result every time |
| Real machine sleep in production | Added to elapsed time; waiters wake up |

We keep Tokio's two limits (section 2.7).

#### 4.6.4 Platform support

How we count sleep, using the clocks in section 2.1:

| Platform | What we do | Status |
| --- | --- | --- |
| Linux (servers, edge, Android) | Add `CLOCK_BOOTTIME − CLOCK_MONOTONIC` to Tokio's clock | ✅ Supported |
| macOS, iOS | Add `CLOCK_MONOTONIC − CLOCK_UPTIME_RAW` to Tokio's clock | ✅ Supported |
| Windows | Nothing to add: Tokio's clock already counts sleep. We still wake waiters, because when Tokio wakes after sleep is not documented | ✅ Supported |
| Virtual machines (pause, live migration) | The guest OS clocks above. Pauses the guest clocks do not count are found from the next time sample (below) | ⚠️ Pauses are found late, up to one sync interval; leases also need fences |
| Other systems (FreeBSD, WASI, embedded) | Not verified | ❌ Not supported for leases, TTL or holdover until verified |

**Same behavior on every platform.** Code using `toolkit-time` sees the same
result on Linux, macOS and Windows: sleep is counted, waiters wake up, and
leases and TTL expire. Only the way we read the sleep time differs per OS.

**VM pauses the guest cannot see.** On KVM/QEMU, a paused VM's clocks stop
too, so no clock inside the VM shows the pause (P3). The pause is visible only
from outside. The proposal handles it like this:

- **Found from the next time sample.** After resume, the time server's answer is
  about one pause length ahead of our estimate, while our elapsed clock moved
  only a little. That is a hidden pause, not a conflict. We accept the server's
  time at once and add the pause length to our elapsed clock. Leases and TTL
  then expire, and waiters wake up. A sample is also taken at once when any
  request in flight takes much longer, on the server side, than our clock says.
- **Until then, fences protect shared work.** Finding the pause can take up to
  one sync interval. So leases alone never protect shared work: every write
  under a lease carries a fence (section 4.11.4).
- **Check right before acting.** Code that holds a lease checks it right
  before each irreversible step, not once at the start.
- **Lease length against freeze length.** Leases shorter than the longest
  expected VM freeze depend fully on fences. Operators should set storage and
  migration timeouts with this in mind.

**Safe behavior when sleep cannot be measured.** If the OS wall clock jumps
forward much more than our elapsed clock did, the machine probably slept
without us counting it. (A KVM pause does not show up this way, because the
wall clock stopped too; the time sample above finds it.) Then the process becomes untrusted at once (section
4.7.8) and waits for a fresh sample. Leases and TTL on such platforms are not
supported.

### 4.7 Time authority and agreement

#### 4.7.1 The starting point

Problem P8 (section 3) shows two precise, "synced" processes that are 2
minutes apart. A design that trusts any precise source **cannot** prevent
this. The answer is one authority per domain.

#### 4.7.2 What a time authority is

**Decision [Initial]:** every coordination domain has **exactly one time
authority**. Only samples from it can make a reading trusted.

| Authority | When to use it | What must be true |
| --- | --- | --- |
| **Time server** | The normal choice. Required when edge devices take part, and for distributed tests that move time | Its host keeps UTC with NTP or PTP |
| **Database** (sampled by the time engine, not used inside SQL) | No time server, and **every** process in the deployment uses this one database | The database server runs NTP |
| **Host clocks** | Managed infrastructure where operators guarantee NTP on every host | Operators give a written bound on how far two hosts may differ (section 4.7.5) |

Rules:

- The authority is set in configuration and does not change while a process
  runs.
- Every sample, reading and report carries the authority's identity. A
  mismatch shows up in logs, metrics and the time server's status.
- Other sources may be read as **witnesses** (section 4.7.9). They never make a
  reading trusted.

This fixes P8: B's authority is the time server. When B loses it, B keeps its
last estimate for a while (holdover) and then becomes untrusted. The database
never makes B trusted.

#### 4.7.3 One process, one domain

**Decision [Initial]:** a process belongs to **exactly one** coordination
domain.

- All Gears in a process share the process's time state, so they must share
  one domain and one authority. A process whose Gears are configured with
  different domains refuses to start.
- In practice the domain is **the whole deployment**: Gears that share any
  database or exchange any timestamps belong to the same domain, and those
  links connect almost everything.
- So a database can be the authority only in small deployments where every
  process uses that one database. Larger deployments use the time server or
  host clocks.

#### 4.7.4 Five numbers we must not mix up

| Number | Question | Example | Who knows it |
| --- | --- | --- | --- |
| **Measurement uncertainty** | How precisely did I read the authority? | Half the round trip: ±2 ms | The process, from each sample |
| **Relative drift** | How fast may my clock and the authority's timeline move apart? | 300 ppm: 1.08 s per hour | Configured worst case; checked against real samples (section 4.8.7) |
| **Remaining correction** | How much of a backward correction is still being absorbed? | 0.8 s still to slew | The process |
| **Authority accuracy** | How far is the authority from real UTC? | A few milliseconds, for an NTP host | Declared by operators; the time server reports its host's NTP status |
| **Agreement** | How far apart are two processes? | — | Only provable under the conditions in section 4.7.7 |

The first three make up a process's uncertainty **relative to the authority**.
The fourth matters only for **accuracy relative to UTC** (security, section 4.10). The fifth follows from the first three only in some cases.

#### 4.7.5 The uncertainty formula

**Decision [Initial]:** every reading uses this one formula. It is checked on
**every** read.

```text
uncertainty = measurement uncertainty of the last sample
            + relative drift × elapsed time since that sample (sleep included)
            + remaining backward correction
            + host term
```

- The **host term** is zero for a time server or database authority. For host
  clocks it is the operators' bound on host disagreement, or the kernel's own
  NTP error estimate where the operating system gives one.
- A reading is trusted only if `uncertainty ≤ max_error` (section 4.7.8).
- Today's `Discipline::uncertainty()` already adds the remaining backward
  correction. We keep that.

How it changes over time:

| Moment | Uncertainty |
| --- | --- |
| Just before a sample arrives | The formula, with the time since the previous sample |
| Just after accepting a sample (forward step) | Measurement uncertainty of the new sample (+ host term) |
| Just after accepting a sample (backward, slewing) | Measurement uncertainty + the whole correction still to slew; it shrinks as the slew goes on |
| During holdover | Grows by the drift term, until it reaches `max_error` and the reading stops being trusted |
| After machine sleep | The drift term includes the sleep. A long sleep makes the reading untrusted at once |
| After a generation change | Measurement uncertainty of the sample that caused it |

Example: `max_error` is 3.0 s, a new sample has 1.0 s uncertainty, and 2.5 s of
backward correction is still pending. The uncertainty is 3.5 s, so the reading
is **not** trusted. Section 4.8.3 avoids this by stepping instead of slewing when
a slew would push the uncertainty over the budget.

#### 4.7.6 Drift and holdover

**`max_relative_drift_ppm`** is the largest speed difference we allow between
our elapsed clock and the authority's timeline. It includes:

- our own clock's error, after the operating system's corrections;
- the authority's rate changes, which the time server limits on purpose
  (section 4.8.6);
- temperature changes and cheap edge hardware.

It does **not** include our own slewing (that is the remaining correction) or
unmeasured machine sleep (that makes the process untrusted instead, section 4.6.4).

**Holdover:**

```text
maximum holdover = (max_error − measurement uncertainty − host term)
                   / max_relative_drift
```

With defaults (3 s, about 0.05 s, 0, 300 ppm), holdover is about **2.7 hours**.
This is an engineering target based on assumptions, not a guarantee:

| Deployment | Typical drift setting | Holdover | What we can check |
| --- | --- | --- | --- |
| Managed servers, time server authority | 300 ppm (default); lower after measuring | ≥ 2.7 h | The real drift between samples |
| Database authority | 300 ppm | ≥ 2.7 h | The real drift between samples |
| Host clocks | Not used: each host follows its own NTP | — | The kernel's NTP status, where available |
| Unmanaged edge devices | 300 ppm, or higher for poor hardware | ≤ 2.7 h | The real drift between samples |
| Devices with unknown clock quality or unverified sleep | No holdover | — | Nothing: untrusted as soon as the sample is not fresh |

When the drift cannot be bounded (real drift above the setting, or sleep that
cannot be measured), the process stops trusting holdover and needs fresh
samples (section 4.8.7).

#### 4.7.7 When processes agree, and when we cannot know

**Guaranteed agreement.** Two readings A and B satisfy

```text
|time_A − time_B| ≤ uncertainty_A + uncertainty_B ≤ 2 × max_error
```

when **all** of these are true:

1. Same domain, same authority.
2. Same authority generation (no jump of the authority's timeline between
   them).
3. Same test epoch.
4. Both readings are trusted (uncertainty ≤ `max_error`).

**Conditional agreement: holdover.** A process in holdover knows the authority
generation of its **last** sample. It cannot know whether the authority has
jumped since then. So its readings agree with others **only if** the authority
did not jump in the meantime. Example: B is offline in holdover, and the
authority jumps one hour. A follows the jump. A and B are now one hour apart,
and B cannot know.

How we keep this safe:

- **Judgments about other processes need fresh time.** Reclaiming someone
  else's job, deleting data by age, and similar decisions use `settled_now()`,
  which needs a recent sample (section 4.7.8). B in holdover cannot make them.
- **Shared rows carry the authority generation.** When a lease or claim row is
  written with Gears time, the row also stores the authority generation
  [Initial]. A process that sees a row from a different authority generation
  treats its age as **unknown**. It does not reclaim the row until a full
  "holdover + lease TTL" has passed on its own elapsed clock since it first saw
  the row.
- **The authority makes jumps rare.** The time server does not follow its host
  clock's jumps on its own (section 4.8.6), so its timeline jumps only after
  confirmation or by an operator.

**Agreement we cannot establish:**

- different authorities or domains (prevented by configuration);
- an untrusted reading (the API refuses it, section 4.9);
- a process in holdover after the authority jumped (above);
- timestamps from before an authority jump, compared with new ones (section
  4.8.4).

**Database failover.** For a database authority, a failover to a server with a
different clock is an authority change. Clients see it as a normal correction
(managed databases agree within milliseconds) or as a conflict (section 4.8.3).

#### 4.7.8 Trusted, fresh and settled readings

| Level | Conditions | Typical use |
| --- | --- | --- |
| **Trusted** | 1. Last sample came from the domain's authority (signed by the time server, with our nonce). 2. Uncertainty ≤ `max_error` (section 4.7.5). 3. No unresolved conflict (section 4.8.3). 4. After a cold start or loss of trust: two consistent samples | Writing our own timestamps, renewing our own lease |
| **Fresh** | Trusted, and the last sample is younger than the freshness limit (2 × sync interval) | Needed for settled |
| **Settled** | Fresh, and the authority reported in that sample that it is healthy and **not settling** (section 4.8.5), and the process is not settling itself | Judgments about other processes, irreversible decisions |

Holdover readings can be trusted, but never fresh or settled.

#### 4.7.9 Witnesses, switching sources and partitions

- **Holdover [Initial].** When the authority is unreachable, the process keeps
  its estimate while the uncertainty allows (section 4.7.6).
- **Witnesses [Initial, alerts only].** The process may also read the database
  or the OS clock. While trusted, it compares them with the authority and
  reports the difference as a metric. A difference larger than `max_error` plus
  the witness's own uncertainty raises an alert. Witnesses also give the
  best-effort time when nothing is trusted (section 4.9.1). They never make a
  reading trusted.
- **Node monitoring [Initial].** Every process reports its offset from the
  authority, its uncertainty, its trust level and its authority identity to the
  time server. The server shows all nodes in one place and alerts on a node
  that is far from the others, has the wrong authority, or stays untrusted
  (problem P5).
- **Witnesses that extend holdover [Optional].** A process could learn the
  steady offset between the authority and a witness, and use the witness to
  stay trusted longer. We add this only if holdover proves too short.
- **Switching to another address of the same authority** is safe.
- **Switching authority** while running is not allowed.

**Partial partition.** B reaches the database but not the time server (the
authority). The database is a witness for B; it does not make B trusted. B
stays trusted only in holdover, and never fresh. Shared judgments stop on B.
If the **database** is the authority, a process that loses the database also
loses the place where it coordinates, so losing time trust costs nothing extra.

#### 4.7.10 The time server is a dependency

When the time server is the authority, it becomes a dependency of the whole
domain:

- If it is down longer than the holdover (about 2.7 hours), every process
  becomes untrusted at the same time. Work that needs trusted Gears time stops
  everywhere: Gears-time claims, business timestamps, retention and billing.
- Settled decisions (reclaiming, retention) stop much sooner, after the
  freshness limit (about 2 minutes).
- **Not affected:** database-time protocols (section 4.11.3), and issuing and
  checking tokens on hosts whose OS clock is NTP-synced (security time,
  section 4.10).

What we do:

- **[Initial]** The server is small and starts quickly. It keeps its timeline
  record on disk (section 4.8.5), so a restart does not reset safety state.
  Orchestrators restart it automatically. Monitoring alerts when clients lose
  it.
- **[Later]** Several server instances, each on an NTP or PTP host, acting as
  **one** authority. Their possible difference is added to the host term. This
  removes the single point of failure without consensus.

#### 4.7.11 Alternatives we considered

| Alternative | Decision |
| --- | --- |
| Trust every precise source | ❌ Rejected: problem P8 |
| One authority per domain | ✅ Chosen |
| Trust fallback sources that look "compatible" | ❌ Rejected: we cannot check compatibility during a partition |
| Holdover | ✅ Chosen, with an honest, assumption-based duration |
| Witnesses as alerts | ✅ Chosen |
| Authority generation in shared rows, and fresh time for judgments | ✅ Chosen: makes holdover safe without stopping all processes after every correction |
| Waiting a full holdover after every authority jump before anyone trusts the new timeline | ❌ Rejected: stops trusted work everywhere for hours after each correction |
| Several time servers with Marzullo or quorum | ❌ Rejected for now; several instances as one authority later |
| Consensus | ❌ Rejected: not needed for agreement within seconds |

### 4.8 Corrections, jumps and recovery

#### 4.8.1 Five kinds of change

| Kind | Example |
| --- | --- |
| **Normal correction** | Our clock drifted 12 ms since the last sample |
| **Unexpected sample** | The authority suddenly says "+24 hours" |
| **First sync** | A process starts and has no estimate yet |
| **Recovery** | The process was untrusted (long outage, long sleep, OS fallback) and reaches the authority again |
| **Intentional test move** | A test moves time by +30 days |

#### 4.8.2 Is a sample plausible?

**Decision [Initial]:** compare the sample and our estimate **at the same
moment**. Project the sample to "now" by adding the elapsed time since it
arrived. Then:

```text
plausible  if  |our estimate − projected sample| ≤ our uncertainty + sample uncertainty
```

There is no extra threshold. Our uncertainty already contains everything we
know.

- A process offline for a long time has a large uncertainty, so a large
  correction is plausible.
- A process that synced a minute ago has a small uncertainty, so a 10-second
  jump is unexpected.
- **The size of a plausible correction can exceed `max_error`.** Example: our
  estimate is 100 ± 3 s, the sample is 105 ± 3 s. The difference (5 s) is less
  than 3 + 3, so it is plausible: the true time could be 102.5 s. We accept it.

#### 4.8.3 Accept, step, slew or suspend

| Situation | Action | Trusted afterwards? |
| --- | --- | --- |
| Plausible, sample is ahead | **Step forward** at once | If the new uncertainty ≤ `max_error` |
| Plausible, sample is behind, and `sample uncertainty + correction ≤ max_error` | **Slew**: run up to 1% slower until it is absorbed | Yes, during the whole slew (the uncertainty only shrinks) |
| Plausible, sample is behind, and `sample uncertainty + correction > max_error` | **Step back**; new local generation | If the new uncertainty ≤ `max_error` |
| First sync, or recovery from untrusted | Two consistent samples, taken right after each other; then step; new local generation | Yes. **Not settled** if the authority reports settling (section 4.8.5) |
| Not plausible, while we were trusted | **Conflict**: keep our estimate, stop trusted decisions, sync more often, alert, report the conflict to the authority | No, until resolved |
| … the next samples agree with our estimate again | It was a glitch: discard it | Yes |
| … three samples in a row agree with each other, over at least 2 minutes | **Confirmed**: step to the authority's timeline; new local generation; the process starts settling | Yes, not settled |
| Intentional test move (new test epoch, signed, test mode) | Step at once; new local generation | Yes, and settled |

Slewing is used only when the uncertainty stays within budget. So a slew takes
at most `max_error / 1%` = 300 seconds, and no reading is ever trusted with an
uncertainty above `max_error`. Large corrections are always steps. A wrong
24-hour jump that is later reverted costs two steps, not 100 days of slewing.

Why these numbers (more in section 4.15):

- **Two samples at cold start** protect against one bad answer. They do
  **not** prove that the authority itself is right: two samples from the same
  clock are not independent. Section 4.8.5 handles that.
- **Three samples over two minutes** for a conflict: glitches usually last
  seconds; real changes persist. The cost is up to two minutes without trusted
  decisions on the affected process.

#### 4.8.4 Generations: local and authority

| | **Local generation** | **Authority generation** | **Test epoch** |
| --- | --- | --- | --- |
| Scope | One process | The authority's timeline | The test deployment |
| Changes when | Any step of this process's wall time | The authority's timeline jumps (confirmed host change, operator correction, restart without a valid record) | A test moves time on purpose |
| Who changes it | The process | The authority | The authority, in test mode only |
| Promise | Within one local generation, wall readings never go backward | Readings with the same authority generation are comparable (section 4.7.7) | Same test epoch = same test timeline |

Every reading carries all three, plus the authority identity. Each change is
logged and published as an event.

#### 4.8.5 Settling belongs to the authority

**The problem.** If only processes remember settling, a process that restarts
during settling forgets it. Example: the authority jumps 24 hours by mistake.
Running processes detect the conflict and start settling. A retention worker
restarts, gets two consistent (wrong) samples, and deletes data a day early.
The same happens with rolling deployments, autoscaling and crash recovery.

**Decision [Initial]:** settling is a property of the **authority's timeline**,
not of a process.

For a **time server** authority:

- Every signed answer carries: authority identity, authority generation,
  health (healthy or suspect), UTC status (its host's NTP status), and
  **remaining settling time**.
- The server starts settling when its timeline jumps, or when authenticated
  server-side clients report a conflict (edge reports do not count, so an edge
  device cannot stop settled work).
- The remaining settling time is counted on the server's **elapsed** clock, so
  no wall clock change can shorten it. The server stores it on disk regularly.
  After a restart it continues from the stored value; time while the server was
  down does not count. If the stored record is missing or damaged, the server
  starts a new authority generation and a full settling period.
- Settling ends when the period is over **and** no server-side witness (an OS
  clock that its kernel reports as NTP-synced) disagreed with the authority
  during the period. If witnesses keep disagreeing, settling continues until an
  operator acknowledges it.
- A client that loses the server while the authority is settling stays not
  settled until it hears otherwise.

A process that starts during settling learns it from the first sample. A
restart cannot skip it.

**What remains.** A wrong authority clock can produce any number of consistent
samples. Settling only gives operators time to notice. With server-side
witnesses, a persistent disagreement keeps irreversible decisions stopped. In a
deployment **without** such witnesses (for example only edge devices), a wrong
authority is accepted after the settling period. That is a documented
limitation.

For a **database** authority (weaker):

- The database cannot store or sign settling state for us.
- A process that starts compares the database clock with its host's OS clock,
  if the kernel reports that clock as NTP-synced. If they differ by more than
  `max_error`, the process starts not settled and waits a full settling period
  on its own elapsed clock.
- Without such a witness, a restarted process may become settled while other
  processes are still settling. Deployments that need full protection use a
  time server.

For **host clock** authorities (weakest):

- Each process trusts its host's NTP. A process stays untrusted while its
  kernel reports "not synced", and starts settling when it sees its host clock
  jump.
- A restarted process cannot know about earlier jumps. This is acceptable only
  where operators guarantee NTP.

#### 4.8.6 The time server protects its own clock

**Decision [Initial]:**

- **At start,** the server marks itself suspect until its host reports that NTP
  is synced (on Linux from the kernel; elsewhere by an operator setting).
  Containers often start before NTP has corrected the clock.
- **While running,** the server serves its own estimate, built from its host
  clock and its elapsed clock.
- It follows its host clock's normal NTP corrections, but limits the speed of
  its served timeline to `authority_max_rate_ppm`. This keeps clients'
  holdover math valid (section 4.7.6).
- If its host clock **jumps**, the server keeps serving its estimate and marks
  itself suspect. A host change that persists is adopted only after
  confirmation (as in section 4.8.3). Then the authority generation changes and
  settling starts.

A database authority cannot protect itself. Clients see its jumps as conflicts.

#### 4.8.7 A local clock that keeps failing

A broken local clock (drift above the setting, a bad virtual machine clock)
would cause a conflict on every sync.

**Decision [Initial]:** the process measures its real drift from consecutive
samples.

- If the real drift is above `max_relative_drift_ppm`, the process uses the
  measured value (with a safety factor) for its holdover, up to a maximum
  (section 4.15), and raises an alert "this host's clock is unhealthy".
- Above the maximum, holdover is switched off: the process is trusted only for
  the freshness limit after each sample.
- Repeated conflicts in the same direction also raise this alert.

#### 4.8.8 Scenarios

| # | Scenario | What happens | Irreversible decisions (retention, billing, tokens) | Shared leases |
| --- | --- | --- | --- | --- |
| 1 | The time server's host clock jumps 24 h ahead | ✅ The server serves its own estimate and marks itself suspect. Clients hold over. Nothing moves | ✅ Stop while the server is suspect (not settled), then continue | ✅ Unaffected |
| 1b | The server's served time itself jumps 24 h (a bug) | Clients see a conflict and report it. The server starts settling. Clients follow after 2 minutes | ✅ Wait during conflict and settling. Restarted processes also wait. If fixed in time: no damage | ✅ Rows from the old authority generation have "unknown age": no reclaiming until "holdover + TTL" |
| 1c | Same, nobody fixes it, and there are no server-side witnesses | Clients follow; settling ends after the period | ❌ Irreversible decisions run a day early. Documented limitation | Same as 1b |
| 2 | The database jumps 1 h ahead, as a witness | ✅ Alert only | ✅ Unaffected | ✅ Unaffected |
| 2b | The database jumps 1 h ahead, as the authority | Conflict on running processes; they settle. A restarted process waits only if its host clock is an NTP-synced witness | ⚠️ Protected on running processes and on hosts with a witness | ⚠️ Database-time protocols see the jump at once; fences protect writes |
| 3 | A previously accepted bad jump is reverted | ✅ A second conflict, a step back, a new local generation. No slewing | ✅ Wait during conflict and settling | Same as 1b |
| 4 | An edge device starts with its OS clock years wrong | ✅ Untrusted until it gets two signed samples; then it steps | ✅ Not allowed before trust | ✅ No claims before trust |
| 5 | A device wakes after days of sleep | ✅ Elapsed time counted the sleep: timers fire, leases are invalid. The drift term grew beyond `max_error`, so the process is untrusted. Two samples, a step, trusted again | ✅ Wait until settled | ✅ Leases invalid; claim again |
| 6 | Recovery from the OS fallback | ✅ Same as 4 | ✅ Wait until settled | ✅ Wait until trusted |
| 7 | A test moves time on purpose | ✅ New test epoch, step at once | ✅ Run in the new epoch | ✅ Expire if moved past them |

### 4.9 Trust levels and what each operation may do

#### 4.9.1 Three ways to read wall time

| Call | Returns | Use for |
| --- | --- | --- |
| `now()` | Always a `GearsTime`: the best estimate we have | Logs, display, the process's own local work |
| `trusted_now()` | A trusted time, or an error | Writing timestamps other machines will read, claiming free work, renewing your own lease |
| `settled_now()` | A settled time with its uncertainty range, or an error | Decisions about other processes' data, and irreversible decisions |

Rules:

- `trusted_now()` and `settled_now()` **never** return untrusted time. No
  configuration can change that.
- They return their own types. Shared-row helpers accept only trusted time;
  helpers for irreversible actions accept only settled time. The compiler, not
  discipline, prevents mistakes.
- **Most Gear code uses only `now()` and `trusted_now()`.** `settled_now()` is
  used mainly inside toolkit helpers: the retention helper, the reclaim helper,
  billing period helpers. A Gear author rarely calls it.
- `reading()` gives the full picture: time, uncertainty, level, generations,
  authority.

#### 4.9.2 Readings get old

A trusted or settled value is a **snapshot**. It does not stay valid forever.

- Each value remembers when it was taken (on the elapsed clock) and the local
  and authority generations.
- Toolkit helpers check, just before a time-sensitive action, that the value
  is younger than a short limit (section 4.15), that the process is still at the
  same level, and that no generation changed. Otherwise they read the time
  again.
- After a retry, read the time again.
- Even this check cannot bound what happens **after** the action starts (a
  network delay, a lock wait, a paused process). Section 4.11 explains why our
  safety does not depend on that.

#### 4.9.3 The Gear's offline policy

The Gear's configuration decides what the **Gear** does when trusted time is
missing. It never changes what the time API returns.

| Setting | Meaning |
| --- | --- |
| `pause` (**default**) | Work that needs trusted or settled time waits. Everything else continues |
| `local` | Like `pause`, plus: the Gear may keep doing local-only work offline. Records it creates carry best-effort timestamps marked **unverified**. They are checked or re-stamped later, or by the server that receives them |
| `stop_shared_work_after` (optional, a duration) | After this long without trusted time, the Gear stops taking new shared work, such as claiming jobs |

A server that receives timestamps from an edge device keeps them only as
information ("the client said"). It stamps anything that drives its own
decisions with its own trusted time.

#### 4.9.4 Irreversible decisions and stored timestamps

- Use the **earliest** possible current time: the lower end of the range from
  `settled_now()`.
- A stored timestamp written with trusted time may be off by up to `max_error`.
- **Timestamps from before an authority jump.** The authority publishes the
  size of each jump. A stored timestamp from before a jump of size `Δ` may be
  off by up to `|Δ|`. A forward jump makes old rows look older (risk of early
  deletion); a backward jump makes them look newer (late deletion, which is
  safe).

So "delete rows older than the retention period" becomes:

```text
delete if  stored_time + retention + max_error + |Δ of later forward jumps|
           < earliest(settled now)
```

- The meaning of the stored time matters (section 4.11.1). Retention uses the
  time of the event (`observed_at`), so a delay before the write does not
  matter.
- Rows with **unverified** timestamps are never deleted by age until they are
  re-stamped.

#### 4.9.5 Decision table

✅ = allowed · "Waits" = waits until the level is reached (safe) · "Unverified" = allowed with unverified timestamps (policy `local` only)

| Operation | Settled | Trusted, not settled (holdover, settling) | Conflict | Untrusted |
| --- | --- | --- | --- | --- |
| Logs, metrics, display (`now()`) | ✅ | ✅ | ✅ | ✅ |
| Local-only offline work | ✅ | ✅ | Unverified | Unverified |
| Writing timestamps other machines will read | ✅ | ✅ | Waits or unverified | Waits or unverified |
| Claiming free work, renewing your own lease | ✅ | ✅ | Waits | Waits |
| Reclaiming another worker's job | ✅ | Waits | Waits | Waits |
| Retention deletion | ✅ | Waits | Waits | Waits |
| Closing a billing period | ✅ | Waits | Waits | Waits |
| Issuing and validating JWTs, TLS checks (security time, not Gears time) | ✅ if security time is available, otherwise fails safely | Same | Same | Same |
| Elapsed time: timeouts, local leases, TTL | ✅ | ✅ | ✅ | ✅ |

### 4.10 Security time: JWT and TLS

Security checks need **accuracy** (UTC), not just agreement or settling. A
settled reading agrees with the domain. It is close to UTC only if the
authority is.

**Security time [Initial]** is the time used for security checks. It is:

1. the OS clock, if the operating system reports it as NTP-synced (normal on
   managed servers); otherwise
2. Gears time, if it is fresh **and** the authority reports that its host is
   UTC-synced, **without** any test offset; otherwise
3. **not available**.

When security time is not available, checks that need it **fail safely**:
tokens are rejected and TLS connections that need certificate date checks are
refused. Losing time sync never makes checks weaker. The only exception is a
separately designed and approved offline authorization policy, which is out of
scope here.

| Environment | Security time | Result |
| --- | --- | --- |
| Managed server, OS clock synced | OS clock | ✅ Normal checks |
| Edge device with fresh, UTC-synced Gears time | Gears time | ✅ Normal checks |
| Edge device without trustworthy UTC | Not available | ✅ Fails safely |
| Process in holdover (edge) | Not available (not fresh) | ✅ Fails safely |
| Process in a conflict | OS clock if synced, else not available | ✅ Safe |
| Process settling after a large jump | OS clock if synced, else not available | ✅ Safe |
| Test environment with moved time | Real UTC, never the test offset | ✅ Certificates and real tokens still work |

How we use the libraries, without weakening them:

- **JWT validation.** jsonwebtoken checks `exp` and `nbf` against the system
  clock, with a leeway; it offers no way to pass in a time. We keep its checks
  on. Our own claim check (`toolkit-auth::validate_claims`, today using
  `OffsetDateTime::now_utc()` directly) uses security time instead, with the
  same leeway. A token must pass **both**. RFC 7519 allows "some small leeway,
  usually no more than a few minutes" for clock differences.
- **JWT issuing.** `iat`, `nbf` and `exp` come from security time **only**.
  Issuing does not wait for trusted or settled Gears time: other services
  check a token against UTC, not against our domain's timeline. So a time
  server outage or a settling period never stops logins on hosts with an
  NTP-synced OS clock. When security time is not available, issuing fails.
- **TLS.** RFC 5280 requires the current time to be inside the certificate's
  validity period. rustls offers a supported hook for the time
  (`ClientConfig::builder_with_details` with a `TimeProvider`). We use it to
  supply security time, and fail when it is not available.
- **The time sync channel.** A device whose clock is years wrong cannot check
  certificate dates, so ordinary TLS to the time server fails. The answers are
  signed for this reason. How the channel authenticates the server without
  certificate dates is an open question (section 4.19).

We change a library's behavior only through a hook it supports, or by adding
checks on top. We never turn its checks off.

### 4.11 Database time and shared rows

#### 4.11.1 What a timestamp means

| Name | Meaning | Who uses it |
| --- | --- | --- |
| `event_at` / `observed_at` | When the event happened, as the application saw it | Business data, retention, billing |
| `written_at` | When the database applied the statement | Leases, claims, heartbeats |
| `committed_at` | When the transaction committed | Rarely needed; most databases do not provide it portably |

Each column has one meaning, and the protocol says which. An `observed_at`
value read some seconds before the write is still correct. A `written_at` value
supplied by the application is late by the delay before the statement runs.

#### 4.11.2 Gears time or database time

The existing `toolkit-db` already supports both: `DbClock::from_fn` binds a time
from the application, and `DbClock::Database` reads the database clock in SQL.
Lease helpers (`LeaseColumns`) claim, renew and release with a claim id and a
fence. Tests cover both modes and a slow holder being fenced, on SQLite,
PostgreSQL and MySQL.

**The delay problem with application time** is problem P11 (section 3): no
database timeout can bound the delay between reading the time and the
statement running.

| Concern | Gears time in SQL | Database time in SQL |
| --- | --- | --- |
| Skew between workers | ❌ Up to 2 × `max_error` | ✅ None: one clock |
| Delay before the statement runs | ❌ Not bounded; `written_at` may be late | ✅ No delay with PostgreSQL `clock_timestamp()` (the real time when evaluated). ⚠️ MySQL `UTC_TIMESTAMP(6)` and SQLite `'now'` use the time the statement started, before lock waits |
| Database clock jumps | ✅ Filtered by the sync rules | ❌ Affects all workers at once (fences protect writes) |
| Database failover | ✅ Unaffected | ⚠️ The new primary's clock may differ slightly |
| Time server unreachable | ⚠️ Holdover, then shared work waits | ✅ Keeps working while the database is reachable |
| Moving time in tests | ✅ Wall and elapsed moves | ⚠️ Wall moves only (test offset added in SQL) |
| Business meaning (billing, retention, data sent elsewhere) | ✅ Agrees with the rest of the system | ❌ Different clock |
| Existing schemas | ⚠️ Need migration | ✅ Compatible |

#### 4.11.3 Decision: each protocol declares its time authority

**Decision [Initial]:**

- Every coordination protocol (a lease table, a job queue, a retention job)
  declares **Gears time** or **database time**, once.
- **Database time is the default for protocols that live entirely in one
  database** and need `written_at`: leases, claims, queues, heartbeats. It
  removes worker skew and the delay problem.
- **Gears time is required for business times** (`observed_at`): billing,
  retention, anything shown to users or sent to other services.
- Database-time protocols use only the `toolkit-db` helpers:
  `clock_timestamp()` on PostgreSQL, `UTC_TIMESTAMP(6)` on MySQL (not
  `CURRENT_TIMESTAMP`, which depends on the session time zone), SQLite only on
  one machine. In test mode the helpers add the test wall offset.
- One table's time columns use one authority. Database-time values are never
  compared with Gears time in application code.
- **Any database clock use outside these helpers is banned** (Dylint): `NOW()`,
  `CURRENT_TIMESTAMP`, `DEFAULT now()`, `ON UPDATE CURRENT_TIMESTAMP`, triggers
  and database jobs that use the database clock.
- Gears-time lease rows also store the authority generation (section 4.7.7).

**What the delay target means now.** We still aim for a short delay `λ` between
reading the time and the statement running (a target, section 4.15). Helpers help
by getting the database connection first, reading the time last, and reading it
again after retries. But **safety never depends on `λ`**: ownership depends on
fences (section 4.11.5), and retention uses `observed_at` (section 4.9.4). Exceeding
the target can only cause extra reclaims and duplicate work, which fences and
idempotency handle. We measure the real delay and alert when it exceeds the
target.

Other systems agree: ShedLock recommends database time because application
clocks may differ, but has no fencing; Quartz requires node clocks within one
second; Kubernetes leader election trusts no other node's timestamp; Hazelcast's
`FencedLock` hands out a growing fencing token (section 4.20).

#### 4.11.4 The ownership protocol

All steps are required **[Initial]**.

| Step | Rule |
| --- | --- |
| **Claim** | One conditional update: only if the row is free or its lease expired. Sets a new **unique claim id**, increases the **fence** by one, sets the expiry. Success means exactly one row changed |
| **Local lease** | The worker measures its lease on its own elapsed clock from the moment it **sent** the claim, minus a margin. It never compares the row's expiry with its own wall clock |
| **Renewal** | Conditional on the claim id. If no row changed, the job is lost |
| **Release** | Conditional on the claim id. The fence is not reset |
| **Protected write** | Every write of the job's results checks the claim id **in the same statement or transaction**, and checks that one row changed |
| **A stale worker resumes after a pause** | Its next protected write changes no row. It stops at once and starts no new side effects |
| **External side effects** | Pass the fence to the other system if it can reject lower fences. Otherwise use an idempotency key per logical operation (job id plus step), so a new owner's retry is not done twice. Best: record the side effect in the database, under the fence, in the same transaction, and deliver it later through an outbox |

#### 4.11.5 What fences guarantee, and what clocks guarantee

| | Fences | Clocks |
| --- | --- | --- |
| Protected writes in the same database | ✅ Only the current owner's writes succeed, however wrong any clock is | ❌ No guarantee |
| When a worker gives up | — | ✅ The local lease says when to stop |
| When others take over | — | ✅ Expiry decides when a job can be reclaimed |
| Duplicate external side effects | ⚠️ Only if the external system checks the fence | ⚠️ Fewer with good clocks, never zero |
| Exactly-once side effects | ❌ | ❌ Needs idempotency or an outbox |

Clocks decide **when**. Fences decide **who**.

#### 4.11.6 Existing schemas

Existing tables with `DEFAULT now()` or `ON UPDATE CURRENT_TIMESTAMP` go on a
baseline list. The lint fails only for new uses. Each table becomes a declared
database-time protocol or moves to Gears time when its Gear migrates.

### 4.12 Daylight saving time

- Elapsed time ignores the calendar. Wall time is UTC. Daylight saving time
  changes neither.
- Everything stored, sent and compared is a UTC time or an exact duration.
- Forbidden: local time reads (`now_local`, `chrono::Local`, `jiff::Zoned::now`)
  and calendar intervals in SQL (problem P12).
- **[Later]** One helper for rules written in local time ("every day at 09:00
  Berlin"): it computes the next run as a UTC time with jiff, each time. A time
  inside the hour skipped in spring runs at the first valid time after it. A
  time inside the repeated hour in autumn runs once, the first time.

### 4.13 Moving time in tests

#### 4.13.1 One move operation

```text
move { wall: shift by D | set to T | none,  elapsed: forward by D | none }
```

- Wall only: dates (billing, expiry, retention). Elapsed only: timeouts,
  retries, TTL, local leases. Both: "one hour later".
- Wall time moves forward or back. Elapsed time moves only forward.
- A move starts a new test epoch. It is not a conflict and does not start
  settling.
- **[Initial]** Moving time across processes needs a **time server in test
  mode**, also in deployments whose production authority is the database or
  host clocks. Unit tests and simulated clusters do not need one.
- **[Initial]** Production refuses moves: the server must be in test mode, the
  answer must be signed, and the client must allow moves in its configuration.
- **[Initial]** Under plain `cargo test`, moves refuse to run with a clear
  error. Tests that move time run under nextest.
- Database-time protocols add the test wall offset from the process time state
  to their SQL, so wall moves reach them. Elapsed-only moves do not change
  database expiry.

#### 4.13.2 Four steps after a move

1. **Advanced:** the time server changed the test epoch and offsets.
2. **Observed:** a process applied them and woke all its waiters. It then
   reports the new epoch. **This report is the acknowledgement.**
3. **Timers processed:** the woken timers ran.
4. **Work completed:** everything those timers started has finished, also in
   other processes.

An acknowledgement covers steps 1 and 2 only. Tests check results with
"eventually" assertions: poll for the expected state, with a real-time limit.

#### 4.13.3 What each test level guarantees

| Level | ✅ Guarantees | ❌ Does not guarantee |
| --- | --- | --- |
| Unit test | After a move, every timer in this process sees the new time. Single-threaded runtime: repeatable | The order of timers that expire together |
| Simulated cluster | Each simulated host observes a move at its next sync; repeatable on paused time | Anything about application Gears (they are not in it) |
| Distributed test | Every process that acknowledged has observed the move | When timers run or work completes; the order between processes; timers in section 4.16.3 |

#### 4.13.4 Scenarios in distributed tests

| Scenario | What happens | What the test does |
| --- | --- | --- |
| A observes a move before B | For up to one sync interval, they are in different epochs | Wait for all acknowledgements before checking |
| A's timeout fires and calls B, which has not observed yet | B handles the call on its old time | Accept the race. [Later] Messages carry the epoch; a receiver that sees a newer one syncs at once |
| All acknowledged, but woken tasks still run | Normal | "Eventually" assertions |
| A process restarts after several moves | Its first sync brings the current epoch and offsets | Wait for its acknowledgement |
| A process joins during a move | Same as a restart | Same |
| A participant is unreachable | No acknowledgement | The wait has a real-time limit; the test fails and names the missing participants |
| A move triggers retries, health checks and timeouts at once | Expected; health checks may fail for a moment | Configure health checks for tests, or tolerate a short window |

The "10 × sync interval" rule (section 4.15) is a **recommendation**, not a
guarantee. Full determinism is not required: distributed tests check that the
system reaches the right state, not the exact order of events.

#### 4.13.5 What keeps running on real time

So that a move cannot break the machinery that delivers it:

- the sync engine's interval and sample timeouts;
- the wake-up watcher;
- test control calls and the test harness's own waits;
- the time server's own estimate, and its settling countdown;
- log and metric export, and `Stopwatch`.

These use an internal real clock, not the public API.

### 4.14 Preventing mistakes

Problem P2 shows that the wrong time call looks almost the same as the right
one, and review does not catch it. So the build checks it: one import, a lint
for every other time source, and types that cannot be mixed.

#### 4.14.1 One import for Gear code

- **[Initial]** Gear code imports time from one crate, `time_server_sdk`.
  Toolkit libraries use `toolkit-time`. Both reach the same process state.
- The wrapper over Tokio is **the one place** where machine sleep and test
  moves enter the elapsed clock. A direct Tokio call misses both. With one
  wrapper, a lint can simply ban the rest.

#### 4.14.2 No other time sources

- **[Initial]** Gear code and toolkit libraries get time only from our time
  API. Clippy (`disallowed_methods`, `disallowed_types`) forbids:
  - wall clock reads: `SystemTime::now`, `OffsetDateTime::now_utc` and
    `now_local`, `UtcDateTime::now`, `chrono::Utc::now` and `Local::now`,
    `jiff::Timestamp::now` and `Zoned::now`;
  - monotonic reads and waits: `std::time::Instant::now`, `tokio::time::*`,
    `std::thread::sleep`, `mpsc::Receiver::recv_timeout`,
    `Condvar::wait_timeout`;
  - other clocks: `quanta`, `governor::clock::DefaultClock`;
  - types in our structs: `std::time::Instant`, `tokio::time::Instant`.
- **[Initial]** Dylint forbids database clock use outside the `toolkit-db`
  helpers, and calendar intervals in SQL.
- **Adapters** use only hooks the library supports: governor (our clock),
  backon (our `sleep`), `tower` timeout and retry layers and toolkit HTTP and
  gRPC retries (our elapsed clock), rustls (security time). jsonwebtoken: see
  section 4.10.
- An exception needs `#[allow(..., reason = "...")]` where it happens. The time
  crates themselves are the main exception.

#### 4.14.3 Types that make mistakes hard

- **Types [Initial]:**
  - `GearsTime` (wall) and `Instant` (elapsed) cannot be mixed.
  - Timeouts, sleeps and `Deadline` accept only `Duration` or `Instant`.
  - `trusted_now()` and `settled_now()` return their own types, which remember
    when they were taken. Shared-row helpers need trusted time; irreversible
    helpers need settled time.
  - `Instant` cannot be serialized.
  - No automatic conversion from a plain `Timestamp` to `GearsTime`.
- **Dylint [Later]:** a deadline built from wall time; a loop that waits for a
  wall time with a relative sleep; serde derives on structs that contain an
  `Instant`.

#### 4.14.4 Rules a machine checks

| Rule | Tool |
| --- | --- |
| No direct wall clock reads, monotonic reads or waits | Clippy `disallowed_methods` |
| No `std`/Tokio `Instant` in our types; no `quanta`, governor default clock | Clippy `disallowed_types` |
| No database clock outside declared `toolkit-db` helpers; no calendar intervals in SQL | Dylint |
| Shared-row and irreversible helpers need trusted or settled time | Types |
| One version of the time crate per workspace | cargo-deny |
| A process's Gears all name the same domain | Checked at start |
| Time-moving tests run under nextest | Checked at run time |
| Every exception has a reason | Clippy `allow_attributes_without_reason` |
| Generated lint configuration is up to date | `make check-clock-lint` |

### 4.15 Numbers

Defaults. All can be configured. Each has its assumption.

| Number | Default | Assumption and consequence |
| --- | --- | --- |
| `max_error` | 3 s | "1 to 3 seconds is fine." Smaller values shorten holdover |
| `max_relative_drift_ppm` | 300 ppm | Our clock ±200 ppm (computer crystals are usually ±30–50 ppm, rarely 500) plus the authority ±100 ppm (`authority_max_rate_ppm`) |
| Maximum measured drift before holdover is switched off | 1,000 ppm | Beyond this, the host clock is treated as broken (section 4.8.7) |
| Holdover | About 2.7 h | `(3 s − 0.05 s) / 300 ppm`. A target, not a guarantee (section 4.7.6) |
| Sync interval | 64 s | One request per minute per process |
| Freshness limit | 2 × sync interval (about 2 min) | Settled decisions stop this long after losing the authority |
| Sync interval in e2e tests | 1 s | A move is observed within about a second |
| Slew speed | 1% | Slews finish within 300 s |
| Cold start confirmation | 2 samples, back to back | Protects against one bad answer, not against a wrong authority |
| Conflict confirmation | 3 samples over ≥ 2 minutes | Glitches last seconds. Costs up to 2 minutes without trusted decisions |
| Settling period | 1 hour, on the authority's elapsed clock | Operators notice and revert a mistaken change within an hour. Delays irreversible work by an hour after a jump |
| Maximum age of a trusted value before a sensitive action | 1 s | Helpers read the time again if it is older |
| Delay target `λ` (time read → statement runs) | 5 s | A target, measured and alerted; not a bound (section 4.11.3) |
| Margin for comparing Gears-time values from two machines | 2 × `max_error` + `λ` = 11 s | Tunes reclaiming; safety comes from fences |
| Minimum lease TTL on Gears-time rows | 3 × margin = 33 s | Keeps the margin a small part of the lease. Database-time leases need no clock margin |
| Retention grace | ≥ `max_error` + `|Δ|` of recent forward authority jumps | Section 4.9.4 |
| Wake-up detection | Operating system notice where available; otherwise a check every 1 s (servers) or 10 s (battery devices) | Faster detection costs battery |
| Shortest timeout an e2e test should move | 10 × the e2e sync interval | A recommendation, not a guarantee |
| Warning rate when untrusted | Once per 60 s | Visible, not noisy |

### 4.16 Guarantees and limits

What the proposal assumes, what enforces each promise, and what stays outside
our control.

#### 4.16.1 What we assume about the infrastructure

If one of these is false, a promise above does not hold. "Checked" means we can
detect a violation; "not checked" means we cannot.

| # | Assumption | Checked? |
| --- | --- | --- |
| 1 | The authority's host keeps UTC through NTP or PTP | Partly: the server reports its host's NTP status where the OS gives it |
| 2 | The time server's signing key is secret, and clients have the right public keys | Not checked |
| 3 | A database authority runs NTP | Partly: witnesses on NTP-synced hosts |
| 4 | Host clocks drift less than the configured worst case | Yes: measured between samples |
| 5 | The machine's sleep is counted, or a missed sleep is visible as an OS wall clock jump | Partly; unverified platforms are not supported for leases and holdover |
| 6 | Networks may delay, drop or replay messages, but cannot forge signed answers | Not checked |
| 7 | Edge devices, their OS clocks and their reports are **not** trusted | — (we assume nothing) |
| 8 | Test mode is never enabled in production | Partly: three guards |
| 9 | All processes in a domain use the same authority | Yes: authority identity in every report |
| 10 | Host clock authorities: operators guarantee a bound on host disagreement | Not checked, except the kernel's NTP estimate where available |
| 11 | The platform plane authenticates services | Not checked here |

#### 4.16.2 What enforces each guarantee

| Guarantee | Enforced by |
| --- | --- |
| Wall and elapsed time cannot be mixed | Type system |
| Shared-row helpers get trusted time; irreversible helpers get settled time | Type system |
| `trusted_now()` never returns untrusted time; trust is checked on every read | Implementation |
| No reading is trusted with uncertainty above `max_error` | Implementation |
| A restart cannot skip the authority's settling (time server) | Implementation |
| Losing time sync never weakens security checks | Implementation |
| Elapsed time counts machine sleep | Implementation, on supported platforms (section 4.6.4) |
| Only the current owner's protected writes succeed | Implementation (fences in SQL) |
| Agreement within 2 × `max_error` | Infrastructure assumptions 1, 4, 9 (section 4.16.1), under the conditions in section 4.7.7 |
| Holdover of about 2.7 hours | Infrastructure assumption 4 |
| Accuracy relative to UTC | Infrastructure assumption 1 |
| A restart cannot skip settling (database or host authority) | Best effort (witnesses) |
| Delay target `λ` | Best effort (measured) |
| All processes observe a test move at the same moment | ❌ Unsupported |
| Exactly-once external side effects | ❌ Unsupported without idempotency or an outbox |
| Timers in section 4.16.3 follow test moves | ❌ Unsupported |

#### 4.16.3 What we cannot control

Some timers are outside our code. A lint cannot see them, and test moves do
not reach them. In e2e tests we set them shorter through configuration.

| Where | Examples |
| --- | --- |
| Libraries with their own internal timers | librdkafka, apalis (futures-timer), sqlx pool idle time and max lifetime, internal timeouts of hyper, reqwest and tonic, the OpenTelemetry batch exporter |
| Other servers | Redis lock TTL (`PX`), PostgreSQL `statement_timeout` and `lock_timeout`, Kafka broker session timeouts, token lifetimes of the identity provider |
| The operating system | TCP keepalive, DNS caches |

### 4.17 Risks

| Risk | What we do | What remains |
| --- | --- | --- |
| The authority's clock is wrong | Self-protection; NTP check at start; witnesses; conflicts; settling on the authority | A slow, steady error is followed by everyone. Without server-side witnesses, a mistaken change not reverted within the settling period causes irreversible errors |
| A restart skips safety rules | Settling stored by the time server | Weaker for database and host authorities |
| A process in holdover disagrees after an authority jump | Fresh time for judgments; authority generation in lease rows | Business timestamps written in holdover may be off by the jump |
| The time server is down for long | Fast restart, timeline record, alerts; later several instances | Settled work stops after about 2 minutes; all trusted work after about 2.7 hours |
| The drift assumption is wrong | Measured drift; holdover switched off above 1,000 ppm | Until the first measurement, the default is assumed |
| Machine sleep is not counted | Detected through OS wall clock jumps; platform list | Unverified platforms and some VMs |
| A process acts on bad or old time | Three levels; values remember when they were taken | Delays after the action starts |
| Losing sync weakens security | Security time; fail safely | Edge devices without UTC cannot validate tokens offline |
| An old worker writes after losing its lease | The full ownership protocol | External systems that accept neither fences nor idempotency keys |
| A database clock jump with database-time protocols | Affects all workers equally; fences protect writes | Leases may expire early everywhere at once |
| Test moves in production | Three guards | — |
| Processes observe a test move at different moments | Acknowledgements and "eventually" assertions | Races within one sync interval |

### 4.18 Scope: initial, later, optional

| Initial | Later | Optional |
| --- | --- | --- |
| One authority per domain, one domain per process; holdover; witnesses as alerts | Several server instances as one authority | Witnesses that extend holdover |
| Uncertainty formula; plausibility; steps, slews, generations; measured drift | Epoch in message headers | Dylint rules for wrong-kind-of-time patterns |
| Authority metadata and settling with a timeline record on disk | Local-time rule helper | |
| Server waits for NTP at start; rate-limited served time | Edge-facing time server route | |
| `now()`, `trusted_now()`, `settled_now()`; snapshots; offline policy | NTP interface for NTP-only devices | |
| Security time; fail safely; library hooks | | |
| One elapsed clock that counts sleep; wake-up detection | | |
| The move operation with guards; acknowledgements | | |
| Protocol-declared database time; ownership protocol; authority generation in lease rows | | |
| Clippy, Dylint SQL, cargo-deny rules; adapters | | |

### 4.19 Open questions

- **The time sync channel on devices with a wrong clock:** how does a device
  authenticate the time server when it cannot check certificate dates?
- **Offline authorization:** do edge devices need to accept tokens without
  trustworthy UTC? If yes, it needs its own design and approval.
- **Unverified timestamps:** how are they marked and re-stamped?
- **Which operations exactly** need `settled_now()`? Section 4.9.5 is the
  starting list.
- **Blocking API:** which blocking waits do we offer, or do we move that code to
  Tokio?
- **Existing schemas:** which tables become database-time protocols?
- **Signing key rotation:** two trusted keys at once, then remove the old one.
- **Before `1.0`:** do we enforce one time state per binary?

### 4.20 How other systems do it

| System | What it does | What we take |
| --- | --- | --- |
| **Erlang/OTP** | System time = monotonic time + an offset; it changes clock speed instead of jumping ([docs](https://www.erlang.org/doc/apps/erts/time_correction.html)) | Local clock + offset; slewing for small corrections |
| **Kubernetes leader election** | Never compares another node's timestamp with its own clock; measures from its own observation ([docs](https://pkg.go.dev/k8s.io/client-go/tools/leaderelection)) | Local leases from our own observation; rows of unknown age wait |
| **CockroachDB** | A node whose clock is too far off stops itself; HLC ([docs](https://docs.cockroachlabs.com/docs/stable/operational-faqs)) | `stop_shared_work_after`; HLC |
| **TigerBeetle** | Refuses requests when not enough clocks agree ([Jepsen](https://jepsen.io/analyses/tigerbeetle-0.16.11)) | Stop decisions when time cannot be trusted; we use one authority, not a quorum |
| **Google Spanner** (TrueTime) | Time as an interval; waits out the uncertainty | Uncertainty ranges; the earliest bound for irreversible decisions |
| **ShedLock** | Recommends database time (`usingDbTime()`); assumes synchronized clocks; no fencing ([README](https://github.com/lukas-krecan/ShedLock)) | Database time as an explicit choice; fences on top |
| **Quartz** clustering | Requires node clocks "within a second of each other" ([docs](https://www.quartz-scheduler.org/documentation/quartz-2.3.0/configuration/ConfigJDBCJobStoreClustering.html)) | Write clock assumptions down |
| **Hazelcast `FencedLock`** | A monotonic fencing token per new owner, because a paused holder may not know it lost the lock ([docs](https://docs.hazelcast.com/hazelcast/latest/data-structures/fencedlock)) | Required fences, passed to external systems |
| **.NET `TimeProvider`** | One abstraction for wall time and timers; the fake moves both ([docs](https://learn.microsoft.com/en-us/dotnet/core/extensions/timeprovider-testing)) | One move for wall and elapsed time |
| **Go `testing/synctest`** | A test bubble with its own fake clock ([blog](https://go.dev/blog/synctest)) | Isolation; we use one process per test |
| **Akka `ManualTime`** | Scheduler replaced by configuration at start ([docs](https://doc.akka.io/api/akka-core/current/akka/actor/testkit/typed/scaladsl/ManualTime.html)) | Test time switched on by configuration |
| **Tokio** | `pause` needs the single-threaded runtime; `advance` fires expired timers together, in any order, and does not wait for them ([pause](https://docs.rs/tokio/latest/tokio/time/fn.pause.html), [advance](https://docs.rs/tokio/latest/tokio/time/fn.advance.html)) | Our unit-test level; acknowledgements do not wait for woken work |
| **Temporal** test server | Skips time for workflow timers; real sleeps are not controlled ([docs](https://docs.temporal.io/develop/python/best-practices/testing-suite)) | A server that moves time; honest limits |
| **FoundationDB** simulation | All processes in one simulated loop ([forum](https://forums.foundationdb.org/t/flow-determinism-logical-time/4460)) | Our simulated cluster level, without full determinism |

Security sources (section 4.10): [RFC 7519 §4.1.4](https://datatracker.ietf.org/doc/html/rfc7519#section-4.1.4),
[RFC 5280 §6.1.3](https://datatracker.ietf.org/doc/html/rfc5280#section-6.1.3),
[jsonwebtoken `Validation`](https://docs.rs/jsonwebtoken/latest/jsonwebtoken/struct.Validation.html),
[rustls `ClientConfig`](https://docs.rs/rustls/latest/rustls/client/struct.ClientConfig.html).
