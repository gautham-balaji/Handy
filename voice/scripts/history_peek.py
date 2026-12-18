#!/usr/bin/env python3
"""Read-only look at recent Handy dictations, to find missed "send" commands.

Prints, for the most recent dictations in Handy's history database:
  A. send-like tails: a word like send/sent/seven/7/... in the last 6 words
  B. short utterances: 3 words or fewer (often a lone "Send.")
  C. to/two: a 6-word window around each "2", "two", "to" or "too"
  D. wake-like starts: the raw transcript starts with "Jarvis" or a spelling
     the recognizer may produce for it ("Travis", "Jervis", ...), optionally
     after "hey", "hi", "ok", "okay", "yo" or "what's up", with a count per
     spelling (Jarvis voice commands, to tune jarvis_name_aliases by hand)

Privacy: the original database is never opened. It is copied (with any
-wal/-shm/-journal sidecars) to a temp dir, the copy is opened read-only, and
the copy is deleted at the end. Sections A and B print only the last 12 words
of an utterance; section C prints only the window around each hit; section D
only the first 8 words. Output goes to the console only. No network.

What history holds (src-tauri/src/managers/history.rs):
transcription_history.transcription_text is the raw transcript, and
post_processed_text the LLM post-processing result (NULL unless it ran). The
text actually pasted (after the transcription hook and voice rules) is not
stored, so "pp" below compares raw against post-processed only.

Usage:
  python voice\\scripts\\history_peek.py --last 300
  python voice\\scripts\\history_peek.py --db PATH --last 100
  python voice\\scripts\\history_peek.py --selftest
"""

import argparse
import hashlib
import io
import os
import re
import shutil
import sqlite3
import string
import sys
import tempfile
from datetime import datetime
from pathlib import Path

TABLE = "transcription_history"
SEND_LIKE = re.compile(r"^(send|sent|sending|sin|sand|cent|scent|seven|sense|7)$", re.IGNORECASE)
TO_TWO = {"2", "two", "to", "too"}
TAIL_WORDS = 6  # section A looks at this many final words
SHORT_WORDS = 3  # section B: utterances of at most this many words
SHOW_WORDS = 12  # sections A and B print at most this many final words
WINDOW_BEFORE, WINDOW_AFTER = 3, 2  # section C: 3 + hit + 2 = 6 words
MAX_C_HITS = 40
# Section D: "Jarvis" and the spellings a recognizer may hear for it (design
# note 6). Never added to the wake phrases automatically.
WAKE_NAMES = ("jarvis", "jervis", "travis", "javis", "jarvas", "service", "davis", "harvest",
              "garvis")
WAKE_START = re.compile(
    r"^(?:hey|hi|ok|okay|yo|what'?s\s+up)?\W*(" + "|".join(WAKE_NAMES) + r")(?![\w'])",
    re.IGNORECASE,
)
FIRST_WORDS = 8  # section D prints at most this many first words
STRIP = string.punctuation + "\u2018\u2019\u201c\u201d\u2026"


def default_db() -> Path:
    appdata = os.environ.get("APPDATA")
    if not appdata:
        raise SystemExit("APPDATA is not set; pass --db PATH")
    return Path(appdata) / "com.pais.handy" / "history.db"


def norm(word: str) -> str:
    """A word without surrounding punctuation, lower-cased: 'Send.' -> 'send'."""
    return word.strip(STRIP).lower()


def last_words(words, n):
    shown = " ".join(words[-n:])
    return ("... " + shown) if len(words) > n else shown


def first_words(words, n):
    shown = " ".join(words[:n])
    return (shown + " ...") if len(words) > n else shown


def wake_name(raw: str):
    """The wake-like spelling `raw` starts with ("travis"), or None."""
    text = raw.replace("\u2019", "'").lstrip(STRIP + " \t\n")
    match = WAKE_START.match(text)
    return match.group(1).lower() if match else None


def local_time(ts) -> str:
    try:
        return datetime.fromtimestamp(int(ts)).strftime("%Y-%m-%d %H:%M:%S")
    except (TypeError, ValueError, OSError, OverflowError):
        return "?"


def copy_database(db: Path, tmp: Path) -> Path:
    """Copies the database and its sidecars into `tmp`; returns the copy."""
    copy = tmp / db.name
    shutil.copy2(db, copy)
    for suffix in ("-wal", "-shm", "-journal"):
        side = db.with_name(db.name + suffix)
        if side.exists():
            shutil.copy2(side, tmp / side.name)
    return copy


def read_rows(copy: Path, last: int):
    """Most recent `last` dictations from the copy, newest first."""
    uri = copy.resolve().as_uri() + "?mode=ro"
    conn = sqlite3.connect(uri, uri=True)
    try:
        tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
        if TABLE not in tables:
            raise SystemExit(f"No {TABLE} table in this database (tables: {sorted(tables)})")
        columns = {r[1] for r in conn.execute(f"PRAGMA table_info({TABLE})")}
        missing = {"id", "timestamp", "transcription_text"} - columns
        if missing:
            raise SystemExit(f"{TABLE} lacks columns {sorted(missing)}")
        pp = "post_processed_text" if "post_processed_text" in columns else "NULL"
        # File transcriptions (source_name set) are not dictations.
        where = "WHERE source_name IS NULL" if "source_name" in columns else ""
        sql = (
            f"SELECT id, timestamp, transcription_text, {pp} FROM {TABLE} {where} "
            "ORDER BY timestamp DESC, id DESC LIMIT ?"
        )
        return conn.execute(sql, (last,)).fetchall()
    finally:
        conn.close()


def peek(rows, out) -> dict:
    """Prints the four sections for `rows`; returns the counts."""
    section_a, section_b, section_c, section_d = [], [], [], []
    d_names = {}
    c_hits = 0
    empty = 0
    for entry_id, ts, raw, post in rows:
        raw = raw or ""
        # What the voice rules saw: the post-processed text when it ran.
        text = post if post else raw
        if post is None or post == "":
            pp = "none"
        else:
            pp = "differs" if post != raw else "same"
        words = text.split()
        if not words:
            empty += 1
            continue
        head = f"#{entry_id}  {local_time(ts)}  pp:{pp:<7}  "
        # Jarvis commands are found on the raw transcript, before any
        # post-processing, so section D reads the raw text.
        name = wake_name(raw)
        if name:
            d_names[name] = d_names.get(name, 0) + 1
            section_d.append(head + first_words(raw.split(), FIRST_WORDS))
        if any(SEND_LIKE.match(norm(w)) for w in words[-TAIL_WORDS:]):
            section_a.append(head + last_words(words, SHOW_WORDS))
        if len(words) <= SHORT_WORDS:
            section_b.append(head + last_words(words, SHOW_WORDS))
        hits = [i for i, w in enumerate(words) if norm(w) in TO_TWO]
        if hits:
            section_c.append(entry_id)
        for i in hits:
            c_hits += 1
            if c_hits > MAX_C_HITS:
                continue
            window = words[max(0, i - WINDOW_BEFORE) : i + WINDOW_AFTER + 1]
            marked = " ".join(
                f"[{w}]" if j == i - max(0, i - WINDOW_BEFORE) else w for j, w in enumerate(window)
            )
            section_c.append((head, marked))

    print(f"Scanned {len(rows)} most recent dictations ({empty} empty, skipped).", file=out)
    print("pp: none = no post-processing; same/differs = raw vs post-processed text.", file=out)

    print(f"\n== A. send-like tails: {len(section_a)} entries", file=out)
    for line in section_a:
        print("  " + line, file=out)

    print(f"\n== B. short utterances (<= {SHORT_WORDS} words): {len(section_b)} entries", file=out)
    for line in section_b:
        print("  " + line, file=out)

    c_entries = sum(1 for item in section_c if not isinstance(item, tuple))
    shown = min(c_hits, MAX_C_HITS)
    print(
        f"\n== C. to/two/too/2: {c_hits} hits in {c_entries} entries (showing {shown})",
        file=out,
    )
    for item in section_c:
        if isinstance(item, tuple):
            head, marked = item
            print(f"  {head}{marked}", file=out)

    spellings = ", ".join(f"{n} {c}" for n, c in sorted(d_names.items(), key=lambda x: (-x[1], x[0])))
    print(
        f"\n== D. wake-like starts: {len(section_d)} entries"
        + (f" ({spellings})" if spellings else ""),
        file=out,
    )
    for line in section_d:
        print("  " + line, file=out)

    return {"scanned": len(rows), "empty": empty, "a": len(section_a), "b": len(section_b),
            "c_entries": c_entries, "c_hits": c_hits, "d": len(section_d), "d_names": d_names}


def run(db: Path, last: int, out) -> dict:
    if not db.is_file():
        raise SystemExit(
            f"History database not found: {db}\n"
            "Pass --db PATH (a portable Handy keeps it in its Data folder)."
        )
    tmp = Path(tempfile.mkdtemp(prefix="history_peek_"))
    try:
        copy = copy_database(db, tmp)
        try:
            rows = read_rows(copy, last)
        except sqlite3.DatabaseError as e:
            raise SystemExit(f"Could not read the copy ({e}). Quit Handy and try again.")
        return peek(rows, out)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


# ---------------------------------------------------------------------------
# Self-test on a synthetic database
# ---------------------------------------------------------------------------

SCHEMA = [
    f"""CREATE TABLE {TABLE} (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        file_name TEXT NOT NULL,
        timestamp INTEGER NOT NULL,
        saved BOOLEAN NOT NULL DEFAULT 0,
        title TEXT NOT NULL,
        transcription_text TEXT NOT NULL
    )""",
    f"ALTER TABLE {TABLE} ADD COLUMN post_processed_text TEXT",
    f"ALTER TABLE {TABLE} ADD COLUMN post_process_prompt TEXT",
    f"ALTER TABLE {TABLE} ADD COLUMN post_process_requested BOOLEAN NOT NULL DEFAULT 0",
    f"ALTER TABLE {TABLE} ADD COLUMN source_name TEXT",
    f"ALTER TABLE {TABLE} ADD COLUMN language TEXT",
    f"ALTER TABLE {TABLE} ADD COLUMN language_source TEXT",
]

LONG = ("I was thinking about the plan for tomorrow and I believe "
        "we should start early so please send it")

# (raw transcription, post-processed text or None, source_name or None)
FAKE = [
    ("Sounds good send", None, None),                         # 1: A, B
    ("Send.", None, None),                                    # 2: A, B
    ("Let's meet at seven", None, None),                      # 3: A
    ("go 2 the store", None, None),                           # 4: C
    ("I want to go too", None, None),                         # 5: C x2
    ("That makes sense to me", None, None),                   # 6: A, C
    (LONG, None, None),                                       # 7: A, truncated
    ("Please call me at 7.", None, None),                     # 8: A
    ("This is a long sentence with many words that ends normally", None, None),  # 9: none
    ("Yes", None, None),                                      # 10: B
    ("the meeting is at two", "The meeting is at 2.", None),  # 11: C, pp differs
    ("send send send", None, "notes.wav"),                    # 12: file, excluded
    ("Hey, Jarvis. Scroll down.", None, None),                # 13: D jarvis
    ("Jarvis.", None, None),                                  # 14: D jarvis, B
    ("What\u2019s up, Travis, new tab", None, None),          # 15: D travis
    ("I told Jarvis about the trip", None, None),             # 16: none (not at the start)
    ("Okay service press enter now and then some more words here", "Okay.", None),  # 17: D raw, B pp
    ("Jarvis's car is red", None, None),                      # 18: none (possessive)
]


def build_fake_db(path: Path):
    conn = sqlite3.connect(path)
    for statement in SCHEMA:
        conn.execute(statement)
    base = 1_766_000_000
    for i, (raw, post, source) in enumerate(FAKE, start=1):
        conn.execute(
            f"INSERT INTO {TABLE} (file_name, timestamp, title, transcription_text, "
            "post_processed_text, source_name) VALUES (?, ?, ?, ?, ?, ?)",
            (f"handy-{base + i}.wav", base + i * 60, "t", raw, post, source),
        )
    conn.commit()
    conn.close()


def section(text: str, name: str) -> str:
    start = text.index(f"== {name}.")
    nxt = text.find("\n== ", start + 1)
    return text[start:] if nxt < 0 else text[start:nxt]


def selftest() -> int:
    tmp = Path(tempfile.mkdtemp(prefix="history_peek_selftest_"))
    try:
        db = tmp / "history.db"
        build_fake_db(db)
        before = hashlib.sha256(db.read_bytes()).hexdigest()
        temps_before = set(Path(tempfile.gettempdir()).glob("history_peek_*"))

        buf = io.StringIO()
        counts = run(db, 300, buf)
        text = buf.getvalue()
        print(text)

        a, b, c = section(text, "A"), section(text, "B"), section(text, "C")
        d = section(text, "D")
        checks = [
            (counts == {"scanned": 17, "empty": 0, "a": 6, "b": 5, "c_entries": 4, "c_hits": 5,
                        "d": 4, "d_names": {"jarvis": 2, "travis": 1, "service": 1}},
             f"counts {counts}"),
            ("#1 " in a and "Sounds good send" in a, "A has 'Sounds good send'"),
            ("#2 " in a and "Send." in a, "A has 'Send.'"),
            ("meet at seven" in a, "A has 'meet at seven'"),
            ("makes sense to me" in a, "A has 'sense'"),
            ("call me at 7." in a, "A has '7.'"),
            ("... tomorrow and I believe we should start early so please send it" in a,
             "A truncates to the last 12 words"),
            ("I was thinking" not in text, "earlier words of a long utterance are not printed"),
            ("#9 " not in text, "an utterance with no hit is not printed"),
            ("#1 " in b and "#2 " in b and "#10 " in b and "#14 " in b and "#17 " in b,
             "B has the five short utterances (#17 by its post-processed text)"),
            ("go [2] the store" in c, "C has 'go [2] the store'"),
            ("I want [to] go too" in c and "want to go [too]" in c, "C marks each hit"),
            ("#11 " in c and "pp:differs" in c and "at [2.]" in c,
             "C uses the post-processed text and flags it"),
            ("pp:none" in a, "no post-processing is flagged as none"),
            ("send send send" not in text and "#12 " not in text, "file transcriptions are excluded"),
            ("(jarvis 2, service 1, travis 1)" in d, "D counts each spelling"),
            ("#13 " in d and "Hey, Jarvis. Scroll down." in d, "D has 'Hey, Jarvis'"),
            ("#14 " in d and "#15 " in d and "Travis, new tab" in d,
             "D has a lone 'Jarvis.' and 'What's up, Travis' (curly apostrophe)"),
            ("#16 " not in d, "D skips 'Jarvis' later in the sentence"),
            ("#18 " not in d, "D skips a possessive 'Jarvis's'"),
            ("Okay service press enter now and then some ..." in d,
             "D uses the raw text and prints only the first 8 words"),
            ("more words here" not in text, "words after the first 8 are not printed"),
            (hashlib.sha256(db.read_bytes()).hexdigest() == before, "the source database is unchanged"),
            (set(Path(tempfile.gettempdir()).glob("history_peek_*")) == temps_before,
             "the temp copy was deleted"),
        ]
        # --last keeps only the newest dictations.
        small = io.StringIO()
        small_counts = run(db, 3, small)
        checks.append((small_counts["scanned"] == 3 and "#17 " in small.getvalue()
                       and "#15 " not in small.getvalue(), "--last 3 sees only #16-#18"))

        failed = [name for ok, name in checks if not ok]
        for ok, name in checks:
            print(("PASS  " if ok else "FAIL  ") + name)
        if failed:
            print(f"\nSELFTEST FAILED: {len(failed)} of {len(checks)} checks")
            return 1
        print(f"\nSELFTEST PASSED: {len(checks)} checks")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main() -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(errors="replace")
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--db", type=Path, help="history.db to read (default: Handy's)")
    parser.add_argument("--last", type=int, default=300, help="most recent dictations to scan")
    parser.add_argument("--selftest", action="store_true", help="run on a synthetic database")
    args = parser.parse_args()
    if args.selftest:
        return selftest()
    if args.last < 1:
        parser.error("--last must be at least 1")
    run(args.db or default_db(), args.last, sys.stdout)
    return 0


if __name__ == "__main__":
    sys.exit(main())
