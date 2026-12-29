"""Isolated PostgreSQL microbenchmark for the first RG membership page.
Run with python3 rg_baseline.py. Set PGBIN to the directory of PostgreSQL 16 binaries.
Creates and removes a private cluster. Output goes to a new run directory.
"""

import csv
import json
import math
import os
import subprocess
import tempfile
from pathlib import Path


def main():
    bin_dir = (
        Path(os.environ["PGBIN"]).resolve() if "PGBIN" in os.environ else Path(".")
    )
    out = Path(tempfile.mkdtemp(prefix="run-", dir=Path.cwd()))
    print(out, flush=True)
    with tempfile.TemporaryDirectory(prefix="rgpg-", dir="/tmp") as tmp:
        env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
        env.update(PGHOST=tmp, PGUSER="bench", PGDATABASE="postgres", PGPORT="5432")

        def run(name, *args):
            return subprocess.check_output(
                [str(bin_dir / name), *args], env=env, cwd=tmp, text=True
            )

        def sql(stmt):
            return run("psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-c", stmt).strip()

        run(
            "initdb",
            "-D",
            "data",
            "-U",
            "bench",
            "--no-locale",
            "-E",
            "UTF8",
            "-A",
            "trust",
        )
        run(
            "pg_ctl",
            "-D",
            "data",
            "-l",
            "log",
            "-o",
            f"-k {tmp} -c listen_addresses='' -c shared_buffers=512MB",
            "-w",
            "start",
        )
        try:
            version = sql("SELECT version()")
            print(version, flush=True)
            (out / "version.txt").write_text(version + "\n")
            # Model the RG columns, PK and lookup index. Omit write-only FK
            # checks and dictionary hydration. 100k users have 3 direct groups each.
            sql("""
            CREATE TABLE gts_type (id smallint PRIMARY KEY, schema_id text UNIQUE NOT NULL);
            INSERT INTO gts_type SELECT i, 'type_'||i FROM generate_series(1,21) i;
            ANALYZE gts_type;
            CREATE TABLE resource_group_membership (
              group_id uuid NOT NULL, gts_type_id smallint NOT NULL, resource_id text NOT NULL,
              created_at timestamptz NOT NULL DEFAULT CURRENT_TIMESTAMP,
              PRIMARY KEY (group_id, gts_type_id, resource_id));
            CREATE INDEX idx_rgm_gts_type_resource ON resource_group_membership(gts_type_id, resource_id);
            INSERT INTO resource_group_membership (group_id, gts_type_id, resource_id)
            SELECT md5('group'||(i%30000))::uuid, 1, md5('user'||(i%100000))::uuid::text
            FROM generate_series(0,299999) i;
            """)
            with (out / "results.csv").open("w") as f:
                writer = csv.writer(f)
                writer.writerow(
                    [
                        "rows",
                        "query",
                        "hits",
                        "samples",
                        "p50_ms",
                        "p95_ms",
                        "mean_ms",
                        "plan",
                        "shared_hits",
                        "shared_reads",
                    ]
                )
                for rows in (300000, 3000000):
                    if rows > 300000:
                        sql("""INSERT INTO resource_group_membership (group_id, gts_type_id, resource_id)
                            SELECT md5('othergroup'||(i%270000))::uuid, (2+i%20)::smallint,
                            md5('other'||i)::uuid::text FROM generate_series(1,2700000) i""")
                    sql("VACUUM ANALYZE resource_group_membership")
                    # Typed simulates the RG resource_type eq filter for a single user type.
                    # Indexed keeps the current query, changing only the physical index.
                    for name, extra in (
                        ("current", ""),
                        (
                            "typed",
                            " AND gts_type_id IN (SELECT id FROM gts_type WHERE schema_id='type_1')",
                        ),
                        ("indexed", ""),
                    ):
                        if name == "indexed":
                            sql(
                                "CREATE INDEX bench_resource_group ON resource_group_membership(resource_id, group_id)"
                            )
                        for hits, offset in ((0, 100000), (3, 0)):
                            query = (
                                "SELECT * FROM resource_group_membership WHERE resource_id = "
                                "md5('user'||(:uid)::text)::uuid::text"
                                + extra
                                + " ORDER BY group_id DESC LIMIT 26;"
                            )
                            sample = query.replace(":uid", str(offset + 42))
                            if len(sql(sample).splitlines()) != hits:
                                raise RuntimeError(
                                    "Unexpected number of matching groups"
                                )
                            fn = f"{rows}-{name}-{hits}"
                            Path(tmp, "q.sql").write_text(
                                f"\\set uid random({offset},{offset + 99999})\n"
                                + query
                                + "\n"
                            )
                            args = [
                                "--random-seed=42",
                                "-n",
                                "-M",
                                "prepared",
                                "-c",
                                "1",
                                "-j",
                                "1",
                                "-f",
                                "q.sql",
                            ]
                            run("pgbench", *args, "-t", "12")
                            n = 200 if name == "current" else 2000
                            raw = run(
                                "pgbench",
                                *args,
                                "-t",
                                str(n),
                                "-l",
                                "--log-prefix=" + fn,
                            )
                            (out / (fn + ".txt")).write_text(raw)
                            lat = sorted(
                                int(line.split()[2]) / 1000
                                for logfile in Path(tmp).glob(fn + ".*")
                                for line in logfile.read_text().splitlines()
                            )
                            if len(lat) != n:
                                raise RuntimeError(
                                    f"Expected {n} latency samples for {fn}"
                                )
                            plan = sql(
                                "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) " + sample
                            )
                            (out / (fn + ".json")).write_text(plan + "\n")
                            top = json.loads(plan)[0]["Plan"]

                            def nodes(p):
                                return [p["Node Type"]] + [
                                    v for c in p.get("Plans", []) for v in nodes(c)
                                ]

                            record = [
                                rows,
                                name,
                                hits,
                                n,
                                lat[math.ceil(0.5 * n) - 1],
                                lat[math.ceil(0.95 * n) - 1],
                                round(sum(lat) / n, 5),
                                " > ".join(nodes(top)),
                                top["Shared Hit Blocks"],
                                top["Shared Read Blocks"],
                            ]
                            writer.writerow(record)
                            f.flush()
                            print(record, flush=True)
                    sql("DROP INDEX bench_resource_group")
        finally:
            run("pg_ctl", "-D", "data", "-m", "fast", "-w", "stop")


if __name__ == "__main__":
    main()
