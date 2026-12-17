#!/usr/bin/env python3
"""Find the Kova panes that match a regex, across every live Kova on the machine.

Usage: find-panes.py PATTERN [PATTERN ...] [--json] [--all]

Each PATTERN is a case-insensitive Python regex; with several, a pane matching any of them is listed
(in any order, each anywhere in the fields below). Matched against each pane's title, cwd,
conversation name (Claude, Codex, Pi, omp or tazu) and subject — i.e. the fields a person
would type when asking "which pane is at X". Only live Kova sockets are asked: a socket
file left behind by a Kova that died, or by a host embedding Kova, is skipped, so a dead
one never reaches the parser and never turns the call red.

Exit 0 even when no pane matches: a search that finds nothing is an answer, not a failure.
Exit 2 on usage error. Panes that closed meanwhile are skipped silently.
"""
import glob
import json
import os
import re
import socket
import sys


def live_sockets():
    """The calling pane's socket when there is one, else every socket of a running Kova."""
    here = os.environ.get("KOVA_SOCKET")
    if here:
        return [here]
    out = []
    for path in sorted(glob.glob("/tmp/kova-*.sock")):
        pid = re.search(r"-(\d+)\.sock$", path)
        try:
            os.kill(int(pid.group(1)), 0)
        except (AttributeError, OSError):
            continue
        out.append(path)
    return out


def ask(path, payload, timeout=3.0):
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(timeout)
    try:
        s.connect(path)
        s.sendall(json.dumps(payload).encode())
        s.shutdown(socket.SHUT_WR)
        buf = b""
        while chunk := s.recv(65536):
            buf += chunk
    finally:
        s.close()
    return json.loads(buf)


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    flags = {a for a in sys.argv[1:] if a.startswith("--")}
    if flags & {"--help", "--h"} or "-h" in sys.argv[1:]:
        print(__doc__)
        sys.exit(0)
    if not args:
        print(__doc__, file=sys.stderr)
        sys.exit(2)
    pats = [re.compile(a, re.I) for a in args]
    as_json = "--json" in flags
    show_all = "--all" in flags

    sockets = live_sockets()
    if not sockets:
        print("no running Kova (no live /tmp/kova-*.sock and KOVA_SOCKET is unset)")
        return

    rows = []
    for path in sockets:
        try:
            answer = ask(path, {"cmd": "list-panes"})
        except (OSError, ValueError) as e:
            print(f"{path}: not answering ({e.__class__.__name__}: {e})", file=sys.stderr)
            continue
        for p in answer.get("data") or []:
            fields = [p.get("title"), p.get("cwd"), p.get("agent_session_name"),
                      p.get("claude_session_name"), p.get("subject")]
            hay = " ".join(f for f in fields if f)
            if any(p_.search(hay) for p_ in pats):
                rows.append((path, p))

    if as_json:
        print(json.dumps([{"socket": s, "pane": p} for s, p in rows], ensure_ascii=False))
        return
    if not rows:
        print(f"no pane matches {' '.join(args)!r} (asked {len(sockets)} live Kova socket(s))")
        return
    for path, p in rows:
        agent = p.get("agent") or ("dormant " + p["dormant_session_id"]
                                   if p.get("dormant_session_id") else "shell")
        name = p.get("agent_session_name") or p.get("claude_session_name") or ""
        line = [path, f"pane {p.get('id')}", f"tab {p.get('tab')}", agent, name,
                p.get("title") or "", p.get("cwd") or ""]
        print(" | ".join(x for x in line if x))
        if show_all:
            print(json.dumps(p, ensure_ascii=False))


if __name__ == "__main__":
    main()
