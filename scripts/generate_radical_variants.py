#!/usr/bin/env python3
"""Offline builder for data/radical_variants.txt.

Maps CJK Radicals Supplement (U+2E80-U+2EFF) and Kangxi Radicals (U+2F00-U+2FDF)
code points onto the ordinary Han characters the dictionary indexes, so queries
like parts=⺮王廾 resolve the same way as parts=竹王廾.

Usage:
    python3 scripts/generate_radical_variants.py
"""

import sys
import unicodedata
from collections import deque
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DATA = ROOT / "data"

VARIANT_FILES = ["component_variants.txt", "char_variants.txt", "jp_variants.txt"]

# Radicals whose dictionary form carries positional/shape information the
# Unicode name does not (names only say "HEART ONE", never "left side of 心").
OVERRIDES = {
    "⺄": "乙",  # SECOND ONE
    "⺋": "卩",  # SEAL
    "⺖": "忄",  # HEART ONE (left)
    "⺗": "心",  # HEART TWO (bottom)
    "⺠": "民",  # CIVILIAN
    "⺡": "氵",  # WATER ONE (left)
    "⺮": "竹",  # BAMBOO (top)
    "⺾": "艹",  # GRASS ONE (top)
    "⺿": "艹",  # GRASS TWO (top)
    "⻏": "阝",  # MOUND ONE (left)
    "⻖": "阝",  # MOUND TWO (right)
    "⺨": "犭",  # DOG (left)
    "⺤": "爫",  # PAW ONE (top)
    "⺥": "爫",  # PAW TWO (top)
    "⺬": "礻",  # SPIRIT ONE (left)
    "⻗": "雨",  # RAIN (top)
    "⺹": "耂",  # OLD (top)
    "⺳": "罒",  # NET THREE (top)
    "⺴": "罒",  # NET FOUR (top)
    "⺅": "亻",  # PERSON (left)
    "⺆": "冂",  # BOX
    "⺒": "巳",  # SNAKE
    "⺓": "幺",  # THREAD
    "⺛": "肀",  # CHOKE (top of 聿)
    "⺟": "母",  # MOTHER
    "⺷": "羊",  # RAM (top)
    "⺸": "羊",  # EWE (top)
    "⺵": "网",  # MESH
    "⻧": "卤",  # C-SIMPLIFIED SALT
}

SUPPLEMENT_START = 0x2E80
SUPPLEMENT_END = 0x2EFF
KANGXI_START = 0x2F00
KANGXI_END = 0x2FDF

SIMPLIFICATION_PREFIXES = ["C-SIMPLIFIED ", "J-SIMPLIFIED ", "SIMPLIFIED "]

# ⺀ (U+2E80) is the 〻 repetition mark, not a component of any indexed word.
KNOWN_UNMAPPED = {"⺀"}


def load_corpus() -> tuple[set[str], set[str], dict[str, list[str]]]:
    covered: set[str] = set()
    by_part: set[str] = set()
    adjacency: dict[str, list[str]] = {}

    for line in (DATA / "radical.yaml").read_text(encoding="utf-8").splitlines():
        fields = line.split("\t")
        if not fields or not fields[0]:
            continue
        covered.add(fields[0])
        for part in line.split()[1:]:
            by_part.add(part)
            covered.add(part)

    for name in VARIANT_FILES:
        for line in (DATA / name).read_text(encoding="utf-8").splitlines():
            fields = line.split()
            if len(fields) < 2:
                continue
            covered.update(fields)
            for source in (fields[0], *fields[1:]):
                for target in (fields[0], *fields[1:]):
                    if source != target and target not in adjacency.setdefault(source, []):
                        adjacency[source].append(target)
    return covered, by_part, adjacency


def kangxi_table() -> dict[str, str]:
    table: dict[str, str] = {}
    for codepoint in range(KANGXI_START, KANGXI_END + 1):
        ch = chr(codepoint)
        try:
            name = unicodedata.name(ch)
        except ValueError:
            continue
        short = name.removeprefix("KANGXI RADICAL ")
        table[short] = unicodedata.normalize("NFKC", ch)
    return table


def resolve_target(ch: str, kangxi: dict[str, str]) -> str | None:
    if ch in OVERRIDES:
        return OVERRIDES[ch]
    if ch in KNOWN_UNMAPPED:
        return None
    try:
        name = unicodedata.name(ch)
    except ValueError:
        return None
    if name.startswith("KANGXI RADICAL "):
        return unicodedata.normalize("NFKC", ch)
    if name.startswith("CJK RADICAL "):
        short = name.removeprefix("CJK RADICAL ")
        for prefix in SIMPLIFICATION_PREFIXES:
            if short.startswith(prefix):
                short = short.removeprefix(prefix)
                break
        for candidate in sorted(kangxi, key=len, reverse=True):
            if short == candidate or short.startswith(candidate + " "):
                return kangxi[candidate]
    return None


def representatives(
    target: str, covered: set[str], by_part: set[str], adjacency: dict[str, list[str]]
) -> list[str]:
    visited = {target}
    queue = deque([(target, 0)])
    by_distance: dict[int, list[str]] = {}
    while queue:
        node, distance = queue.popleft()
        if node in covered:
            by_distance.setdefault(distance, []).append(node)
        if distance >= 1:
            continue
        for neighbor in sorted(adjacency.get(node, [])):
            if neighbor not in visited:
                visited.add(neighbor)
                queue.append((neighbor, distance + 1))

    reps = sorted(by_distance.get(0, []))
    part_reps = sorted(node for node in by_distance.get(1, []) if node in by_part)
    # The lookup expands variants one hop, so both the radical's canonical form
    # and its common dictionary shapes (simplified and positional) must be
    # listed on the line for a query to reach every matching entry.
    return (reps + part_reps)[:8]


def nearest_representative(
    target: str, covered: set[str], by_part: set[str], adjacency: dict[str, list[str]]
) -> str | None:
    reps = representatives(target, covered, by_part, adjacency)
    if reps:
        return reps[0]
    visited = {target}
    queue = deque([(target, 0)])
    while queue:
        node, distance = queue.popleft()
        if node in covered:
            return node
        if distance >= 3:
            continue
        for neighbor in sorted(adjacency.get(node, [])):
            if neighbor not in visited:
                visited.add(neighbor)
                queue.append((neighbor, distance + 1))
    return None


def _unassigned(ch: str) -> bool:
    try:
        unicodedata.name(ch)
        return False
    except ValueError:
        return True


def main() -> int:
    covered, by_part, adjacency = load_corpus()
    kangxi = kangxi_table()

    failures: list[str] = []
    mappings: dict[str, list[str]] = {}
    for codepoint in range(SUPPLEMENT_START, KANGXI_END + 1):
        ch = chr(codepoint)
        target = resolve_target(ch, kangxi)
        if target is None:
            if ch not in KNOWN_UNMAPPED and not _unassigned(ch):
                failures.append(f"{ch} U+{codepoint:04X}: no target")
            continue
        reps = representatives(target, covered, by_part, adjacency) or [
            nearest_representative(target, covered, by_part, adjacency)
        ]
        reps = [rep for rep in reps if rep]
        if not reps:
            failures.append(f"{ch} U+{codepoint:04X}: target {target} uncovered")
            continue
        mappings[ch] = reps

    output = "".join(f"{ch} {' '.join(reps)}\n" for ch, reps in sorted(mappings.items()))
    (DATA / "radical_variants.txt").write_text(output, encoding="utf-8")
    print(f"wrote {len(mappings)} mappings to data/radical_variants.txt")
    for failure in failures:
        print(failure, file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
