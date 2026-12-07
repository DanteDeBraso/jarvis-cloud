#!/usr/bin/env python3
"""Reads conversation journals from a Jarvis Cloud database.

  journal.py DATABASE               list the stored conversations, newest first
  journal.py DATABASE last          show the newest conversation event by event
  journal.py DATABASE ID            show the conversation whose id starts with ID
  journal.py DATABASE last --json   print the stored JSON instead

The database is opened read-only, so this is safe to run beside the live service."""
import json
import sqlite3
import sys
from datetime import datetime


def when(millis):
    """The moment in this machine's time zone, named, because servers and phones often differ."""
    return f"{datetime.fromtimestamp(millis / 1000).astimezone():%Y-%m-%d %H:%M:%S %Z}"


def brief(value, limit=600):
    text = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False)
    return text if len(text) <= limit else f"{text[:limit]}… [{len(text)} characters]"


def line(entry):
    kind, rest = entry.get("k"), {k: v for k, v in entry.items() if k not in ("t", "k")}
    if kind in ("user", "assistant"):
        return f"{kind}{' (typed)' if rest.get('typed') else ''}: {rest.get('text', '')}"
    if kind == "call":
        return f"call {rest.get('name')} {brief(rest.get('args', ''))}  [{rest.get('id')}]"
    if kind == "result":
        return f"result {rest.get('name')} in {rest.get('ms')} ms: {brief(rest.get('result', ''))}"
    if kind == "response":
        usage = rest.get("usage") or {}
        cached = (usage.get("input_token_details") or {}).get("cached_tokens", 0)
        details = f" {brief(rest['details'])}" if rest.get("details") else ""
        return (f"response {rest.get('status')}{details} "
                f"(tokens in {usage.get('input_tokens', 0)}, cached {cached}, out {usage.get('output_tokens', 0)})")
    return f"{kind} {brief(rest)}" if rest else str(kind)


def main():
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    db = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True, timeout=10)
    rows = db.execute("SELECT j.id, j.started_at, a.email, j.body FROM journals j "
                      "JOIN accounts a ON a.id = j.account_id ORDER BY j.started_at DESC").fetchall()
    if len(sys.argv) == 2:
        for conversation, started, email, body in rows:
            entries = json.loads(body).get("entries", [])
            words = sum(entry.get("k") in ("user", "assistant") for entry in entries)
            calls = sum(entry.get("k") == "call" for entry in entries)
            ended = next((entry.get("reason") for entry in reversed(entries) if entry.get("k") == "close"), "?")
            length = entries[-1].get("t", 0) / 1000 if entries else 0
            print(f"{when(started)}  {conversation}  {email}  "
                  f"{length:.0f} s, {words} utterances, {calls} tool calls, ended: {ended}")
        return
    wanted = sys.argv[2]
    found = rows[:1] if wanted == "last" else [row for row in rows if row[0].startswith(wanted)]
    if len(found) != 1:
        raise SystemExit(f"{len(found)} conversations match {wanted!r}")
    conversation, started, email, body = found[0]
    if "--json" in sys.argv:
        print(body)
        return
    document = json.loads(body)
    setup = {key: value for key, value in document.items() if key not in ("entries", "id", "started")}
    print(f"{conversation}  {email}  started {when(started)}  "
          f"{json.dumps(setup, ensure_ascii=False)}")
    for entry in document.get("entries", []):
        print(f"{entry.get('t', 0) / 1000:8.2f} s  {line(entry)}")


if __name__ == "__main__":
    main()
