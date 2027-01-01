#!/usr/bin/env python3
"""Compare v3 protection records to a separately trusted, consistent v3 SQLite snapshot."""
import argparse
from contextlib import closing
from itertools import zip_longest
import json
import os
from pathlib import Path
import re
import sqlite3
import stat


def _identity(path):
    meta = path.lstat()
    if (not stat.S_ISREG(meta.st_mode) or not meta.st_size or meta.st_mode & 0o077
            or meta.st_nlink != 1 or meta.st_uid != os.geteuid()):
        raise ValueError("Expected a private regular journal or snapshot")
    return meta.st_dev, meta.st_ino, meta.st_uid, meta.st_size, meta.st_mtime_ns, meta.st_ctime_ns


def _snapshot_stamp(path):
    if any(os.path.lexists(str(path) + ext) for ext in ("-wal", "-shm", "-journal")):
        raise ValueError("Use a self-contained SQLite backup without sidecars")
    return _identity(path)


def _inspect(conn):
    conn.executescript("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; BEGIN;")
    if conn.execute("PRAGMA user_version").fetchone() != (3,):
        raise ValueError("Only legacy v3 journals can be compared for this upgrade")
    if conn.execute("PRAGMA quick_check(1)").fetchone() != ("ok",):
        raise ValueError("Journal integrity check failed")
    tables = set(conn.execute(
        "SELECT name, type FROM sqlite_master WHERE name IN ('pool','protected_files')"))
    if tables != {("pool", "table"), ("protected_files", "table")}:
        raise ValueError("Missing pool or protection records")
    if any(col[1] == "protection_seal" for col in conn.execute("PRAGMA table_info(pool)")):
        raise ValueError("Unexpected seal in legacy journal")
    records = conn.execute("SELECT id, dev, ino, fingerprint, generation FROM pool").fetchmany(2)
    if len(records) != 1:
        raise ValueError("Expected exactly one enrolled pool")
    row = records[0]
    if not all(isinstance(row[i], str) and re.fullmatch("[a-f0-9]{32}", row[i]) for i in (0, 4)):
        raise ValueError("Unexpected pool or generation")
    if not isinstance(row[3], bytes) or len(row[3]) != 32:
        raise ValueError("Unexpected enrollment fingerprint")
    return row


def compare(journal, trusted, expected_pool_id):
    # The candidate may have outstanding WAL commits. Only the independently
    # supplied, self-contained snapshot can be opened as immutable.
    ids = _identity(journal), _snapshot_stamp(trusted)
    if ids[0][:2] == ids[1][:2]:
        raise ValueError("The comparison requires a different snapshot")
    with closing(sqlite3.connect(journal.absolute().as_uri() + "?mode=ro", uri=True)) as actual, \
         closing(sqlite3.connect(trusted.absolute().as_uri() + "?mode=ro&immutable=1", uri=True)) as prior:
        version = actual.execute("PRAGMA data_version").fetchone()
        enrollment = _inspect(actual)
        if enrollment[0] != expected_pool_id or enrollment != _inspect(prior):
            raise ValueError("Different pool, identity or allocation generation")
        query = "SELECT size,tag FROM protected_files ORDER BY size,tag"
        count = 0
        last = None
        for a, b in zip_longest(actual.execute(query), prior.execute(query)):
            if a != b or a == last:
                raise ValueError("Changed, missing or duplicated protection record")
            size, tag = a
            if not (isinstance(size, int) and 0 < size <= 2 << 40 and isinstance(tag, str)
                    and re.fullmatch("[a-f0-9]{64}", tag)):
                raise ValueError("Malformed protection record")
            count += 1
            last = a
        if not count:
            raise ValueError("No protection records")
        # A WAL writer may commit while the comparison reads an older view.
        # End our snapshot before testing for commits on this same connection.
        actual.commit()
        if version != actual.execute("PRAGMA data_version").fetchone():
            raise ValueError("A transaction committed during comparison")
    if ids != (_identity(journal), _snapshot_stamp(trusted)):
        raise ValueError("A file changed during comparison")
    return {"journal_version": 3, "same_enrollment_and_generation": True,
            "matching_protected_rows": count, "upgrade_executed": False}


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--journal", required=True, type=Path)
    parser.add_argument("--trusted-snapshot", required=True, type=Path)
    parser.add_argument("--expected-pool-id", required=True)
    args = parser.parse_args()
    try:
        print(json.dumps(compare(args.journal, args.trusted_snapshot, args.expected_pool_id), sort_keys=True))
    except (OSError, ValueError, sqlite3.Error):
        parser.exit(1, "Unable to confirm the complete legacy protection set. Keep writes on hold.\n")


if __name__ == "__main__":
    main()
