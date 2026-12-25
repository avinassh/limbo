#!/usr/bin/env python3
# Copyright 2023-2026 the Turso authors. All rights reserved. MIT license.
"""Translate two corpora with each parser of turso_pg_parser, and compare.

The test `translate_corpus` (postgres/parser/tests/translate_corpus.rs)
translates every statement of a corpus and writes one line per statement.
This script builds it twice, with pg_query (the default) and with the
feature `pg_parser`, runs both builds on each corpus, and prints a summary
of the differences:

- how many lines are equal, and how many differ;
- the differences by kind: both errors with different SQLSTATEs, one error
  and one success, both successes with different output. Three more kinds
  hold the rest: both errors with the same SQLSTATE and another message,
  hint or step; a text that the two builds split into different statements;
  and a panic;
- examples of each kind: the first of each group, the largest group
  first, up to --examples.

The corpora:

- turso's own tests: the SQL of the setup blocks and tests of the .sqltest
  files in postgres/conformance/pg-sqltests;
- turso-pg-parser's regression corpus, the statements that psql sends for
  PostgreSQL's regression scripts, if --regress-corpus names it. To make it,
  check out https://github.com/avinassh/pg_parser at the commit that the
  root Cargo.toml names, and run

      cargo run --release -p pg-difftest -- corpus

  It writes target/pg-difftest/corpus/pg18-regress.jsonl.

The files stay in the output directory, <corpus>.<parser>.txt, for `diff`.

Usage:
    postgres/parser/compare_translations.py
    postgres/parser/compare_translations.py --regress-corpus PATH
    postgres/parser/compare_translations.py --examples 10 --out DIR
"""

import argparse
import collections
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PARSERS = {
    "pg_query": [],
    "pg_parser": ["--no-default-features", "--features", "pg_parser"],
}
KINDS = [
    "both errors, different SQLSTATEs",
    "one error, one success",
    "both successes, different output",
    "both errors, same SQLSTATE, another message, hint or step",
    "split into different statements",
    "a panic",
]
WIDTH = 300


def main():
    args = parse_args()
    corpora = {"sqltests": ROOT / "postgres/conformance/pg-sqltests"}
    if args.regress_corpus:
        corpora["regress"] = Path(args.regress_corpus).resolve()
    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    for parser, flags in PARSERS.items():
        for name, corpus in corpora.items():
            translate(flags, corpus, out / f"{name}.{parser}.txt")
    for name, corpus in corpora.items():
        files = [out / f"{name}.{parser}.txt" for parser in PARSERS]
        summarize(name, corpus, *files, args.examples)
    if not args.regress_corpus:
        print("\nThe regression corpus did not run: --regress-corpus names it.")


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--regress-corpus", help="turso-pg-parser's pg18-regress.jsonl")
    parser.add_argument(
        "--out",
        default=os.environ.get("CARGO_TARGET_DIR", str(ROOT / "target")) + "/translate-corpus",
        help="the directory for the files (default: target/translate-corpus)",
    )
    parser.add_argument("--examples", type=int, default=5, help="examples of each kind (default: 5)")
    return parser.parse_args()


def translate(flags, corpus, out):
    command = ["cargo", "test", "-q", "-p", "turso_pg_parser", *flags]
    command += ["--test", "translate_corpus", "--", "--ignored"]
    env = dict(os.environ, TRANSLATE_CORPUS=str(corpus), TRANSLATE_OUT=str(out))
    print("+", " ".join(command), f"  # {corpus.name} -> {out}", flush=True)
    result = subprocess.run(command, cwd=ROOT, env=env, check=False)
    if result.returncode != 0:
        sys.exit(f"translate_corpus failed for {corpus}")


def summarize(name, corpus, query_file, parser_file, examples):
    query = read_lines(query_file)
    parser = read_lines(parser_file)
    print(f"\n== {name}: {corpus} ==")
    print(f"lines: pg_query {len(query)}, pg_parser {len(parser)}")
    by_kind = collections.defaultdict(list)
    equal = 0
    for index in sorted(set(query) | set(parser), key=index_key):
        q, p = query.get(index), parser.get(index)
        if q == p:
            equal += 1
        else:
            by_kind[kind_of(q, p)].append((index, q, p))
    lines = equal + sum(len(v) for v in by_kind.values())
    print(f"equal: {equal}, different: {lines - equal}")
    for kind in KINDS:
        pairs = by_kind.get(kind, [])
        print(f"\n{kind}: {len(pairs)}")
        counts = collections.Counter(group_of(kind, q, p) for _, q, p in pairs)
        for group, count in counts.most_common(10):
            if group:
                print(f"  {count:6}  {group}")
        for index, q, p in chosen_examples(kind, pairs, counts, examples):
            print_example(index, q, p)


def read_lines(path):
    """The lines of an output file by index: (label, statement, outcome)."""
    lines = {}
    with open(path, encoding="utf-8") as f:
        for line in f:
            index, label, statement, outcome = line.rstrip("\n").split("\t", 3)
            lines[index] = (label, statement, outcome)
    return lines


def index_key(index):
    return tuple(int(part) for part in index.split("."))


def kind_of(q, p):
    if q is None or p is None:
        return "split into different statements"
    q_outcome, p_outcome = q[2], p[2]
    if q_outcome.startswith("panic") or p_outcome.startswith("panic"):
        return "a panic"
    q_error, p_error = q_outcome.startswith("error"), p_outcome.startswith("error")
    if q_error and p_error:
        if sqlstate(q_outcome) != sqlstate(p_outcome):
            return "both errors, different SQLSTATEs"
        return "both errors, same SQLSTATE, another message, hint or step"
    if q_error or p_error:
        return "one error, one success"
    if q_outcome != p_outcome:
        return "both successes, different output"
    return "split into different statements"


def sqlstate(outcome):
    """The SQLSTATE of `error <step> <SQLSTATE> ...`."""
    return outcome.split(" ", 3)[2]


def group_of(kind, q, p):
    """What a pair shares with others of its kind, to count them."""
    if kind == "both errors, different SQLSTATEs":
        return f"{step_and_code(q[2])} -> {step_and_code(p[2])}"
    if kind == "both errors, same SQLSTATE, another message, hint or step":
        return f"{step_and_code(q[2])}: {message_start(q[2])}"
    if kind == "one error, one success":
        if q[2].startswith("error"):
            return f"pg_query {step_and_code(q[2])}, pg_parser ok"
        return f"pg_query ok, pg_parser {step_and_code(p[2])}"
    if kind == "both successes, different output":
        return " ".join(q[1].strip('"').upper().split()[:2])
    return ""


def chosen_examples(kind, pairs, counts, examples):
    """The first pair of each group, the largest group first, then the next
    pairs in corpus order, up to `examples`."""
    first = {}
    for pair in pairs:
        first.setdefault(group_of(kind, pair[1], pair[2]), pair)
    chosen = [first[group] for group, _ in counts.most_common()][:examples]
    for pair in pairs:
        if len(chosen) >= examples:
            break
        if pair not in chosen:
            chosen.append(pair)
    return sorted(chosen, key=lambda pair: index_key(pair[0]))


def step_and_code(outcome):
    return " ".join(outcome.split(" ", 3)[1:3])


def message_start(outcome):
    """The message of an error up to its first ':' or '(', for grouping."""
    message = outcome.split(" ", 3)[3]
    for stop in (":", "("):
        message = message.split(stop, 1)[0]
    return message


def print_example(index, q, p):
    label, statement = (q or p)[0], (q or p)[1]
    print(f"  {index}  {label}")
    print(f"    statement: {cut(statement, 0)}")
    if q is None or p is None:
        print(f"    only in {'pg_parser' if q is None else 'pg_query'}'s file")
        return
    if q[1] != p[1]:
        print(f"    pg_parser's statement: {cut(p[1], 0)}")
    start = 0
    if q[2].startswith("ok") and p[2].startswith("ok"):
        common = len(os.path.commonprefix([q[2], p[2]]))
        print(f"    first difference at character {common}")
        start = max(0, common - 80)
    print(f"    pg_query:  {cut(q[2], start)}")
    print(f"    pg_parser: {cut(p[2], start)}")


def cut(text, start):
    end = start + WIDTH
    return ("..." if start else "") + text[start:end] + ("..." if len(text) > end else "")


if __name__ == "__main__":
    main()
