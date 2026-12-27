#!/usr/bin/env python3
"""Offline builder for missing dictionary entries and stroke counts.

Adds three classes of data the dictionary lacks:
  - components used as parts but without their own entry (⻏, 𦥑, 癶, ...)
  - characters known to the pinyin table but absent from the dictionary
  - characters referenced by ids_struct.txt but absent from the dictionary

Decompositions come from data/ids_struct.txt, then cjkvi ids.txt, then the
Unihan radical (single-part entry), then the character itself. Stroke counts
are backfilled from kTotalStrokes for every indexed part that lacks one.

Only appends: existing radical.yaml / stoke.dat lines are never rewritten, and
rerunning the script skips already-present words and characters.

Usage:
    python3 scripts/build_missing_entries.py \
        --ids /path/to/ids.txt \
        --unihan /path/to/Unihan_IRGSources.txt
"""

import argparse
import unicodedata
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DATA = ROOT / "data"

IDS_OPERATORS = {chr(cp) for cp in range(0x2FF0, 0x2FFC)} | {"⿼", "⿽", "⿿"}
IDS_ARITY = {
    **{chr(cp): 2 for cp in range(0x2FF0, 0x2FF2)},
    "⿲": 3,
    "⿳": 3,
    **{chr(cp): 2 for cp in range(0x2FF4, 0x2FFC)},
    "⿼": 2,
    "⿽": 2,
    "⿿": 2,
}
# Circled digits are references to unresolvable component glyphs (CDP);
# a decomposition containing one is incomplete, so the row is rejected.
UNRESOLVED_OPERANDS = {chr(cp) for cp in range(0x2460, 0x2474)}


def is_han(codepoint: int) -> bool:
    return (
        0x3400 <= codepoint <= 0x4DBF
        or 0x4E00 <= codepoint <= 0x9FFF
        or 0xF900 <= codepoint <= 0xFAFF
        or 0x20000 <= codepoint <= 0x2EE5D
        or 0x2F800 <= codepoint <= 0x2FA1F
        or 0x30000 <= codepoint <= 0x323AF
    )


def addable(ch: str) -> bool:
    # Kana, strokes (?), punctuation and PUA characters appear as parts of
    # Japanese-source entries; they stay searchable via by_part but must not
    # become dictionary words.
    codepoint = ord(ch)
    return is_han(codepoint) or 0x2E80 <= codepoint <= 0x2FDF


def load_dictionary() -> tuple[dict[str, list[str]], set[str], dict[str, list[str]]]:
    # The dictionary keeps duplicate rows for some words and the runtime
    # indexes parts from every row, so parts must be collected from all of
    # them rather than a word-keyed map (which keeps only the last row).
    words: dict[str, list[str]] = {}
    parts: set[str] = set()
    local_ids: dict[str, list[str]] = {}
    for line in (DATA / "radical.yaml").read_text(encoding="utf-8").splitlines():
        fields = line.split("\t")
        if fields and fields[0]:
            split = fields[1].split()
            words[fields[0]] = split
            parts.update(split)
    for line in (DATA / "ids_struct.txt").read_text(encoding="utf-8").splitlines():
        fields = line.split("\t")
        if len(fields) == 3:
            local_ids[fields[0]] = fields[2].split()
    return words, parts, local_ids


def load_cjkvi_ids(path: Path) -> dict[str, str]:
    ids: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        fields = line.split("\t")
        if len(fields) < 2 or not fields[0].startswith("U+"):
            continue
        try:
            ch = chr(int(fields[0][2:], 16))
        except (ValueError, OverflowError):
            continue
        sequence = fields[1] if len(fields) == 2 else fields[2]
        ids.setdefault(ch, sequence)
    return ids


def flatten_ids(sequence: str) -> list[str] | None:
    # CHISE/cjkvi rows are usually written compactly ("⿱癶豆", no spaces);
    # strip spaces and parse the prefix structure recursively.
    compact = sequence.replace(" ", "")
    parts: list[str] = []
    position = 0

    def parse_node() -> bool:
        nonlocal position
        if position >= len(compact):
            return False
        ch = compact[position]
        if ch in IDS_ARITY:
            position += 1
            for _ in range(IDS_ARITY[ch]):
                if not parse_node():
                    return False
            return True
        if ch in UNRESOLVED_OPERANDS or not (ch.isprintable() and not ch.isspace()):
            return False
        parts.append(ch)
        position += 1
        return True

    if not parse_node() or position != len(compact) or not parts:
        return None
    return parts


def load_unihan(path: Path) -> tuple[dict[str, str], dict[str, int]]:
    radical_stroke: dict[str, str] = {}
    total_strokes: dict[str, int] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        fields = line.split("\t")
        if len(fields) != 3 or not fields[0].startswith("U+"):
            continue
        try:
            ch = chr(int(fields[0][2:], 16))
        except (ValueError, OverflowError):
            continue
        if fields[1] == "kRSUnicode":
            radical_stroke.setdefault(ch, fields[2].split()[0])
        elif fields[1] == "kTotalStrokes":
            value = fields[2].split()[0]
            try:
                total_strokes.setdefault(ch, int(value))
            except ValueError:
                pass
    return radical_stroke, total_strokes


def radical_character(radical_no: int) -> str | None:
    if not 1 <= radical_no <= 214:
        return None
    return unicodedata.normalize("NFKC", chr(0x2F00 + radical_no - 1))


def decomposition_for(
    ch: str,
    local_ids: dict[str, list[str]],
    cjkvi: dict[str, str],
    radical_stroke: dict[str, str],
) -> tuple[list[str], str] | None:
    if ch in local_ids:
        return local_ids[ch], "ids"
    if ch in cjkvi:
        parts = flatten_ids(cjkvi[ch])
        if parts:
            return parts, "cjkvi"
    if ch in radical_stroke:
        try:
            radical_no = int(radical_stroke[ch].split(".")[0])
        except ValueError:
            return None
        radical_char = radical_character(radical_no)
        if radical_char:
            return [radical_char], "radical"
    return None


# Kana, CJK strokes and punctuation used as parts by Japanese-source entries;
# Unicode publishes no stroke counts for them.
MANUAL_STROKES = {
    "?": 1,
    "？": 1,
    "⺀": 2,
    "〆": 2,
    "〢": 2,
    "い": 2,
    "コ": 2,
    "ユ": 2,
    "リ": 2,
    "㇆": 2,
    "㇇": 1,
    "㇉": 2,
    "㇕": 2,
}


def load_variant_chars() -> dict[str, list[str]]:
    variants: dict[str, list[str]] = {}
    for name in ["component_variants.txt", "char_variants.txt", "jp_variants.txt", "radical_variants.txt"]:
        for line in (DATA / name).read_text(encoding="utf-8").splitlines():
            fields = line.split()
            if len(fields) >= 2:
                variants.setdefault(fields[0], []).extend(fields[1:])
    return variants


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--ids", required=True, help="path to cjkvi ids.txt")
    parser.add_argument("--unihan", required=True, help="path to Unihan_IRGSources.txt")
    args = parser.parse_args()

    words, by_part, local_ids = load_dictionary()

    cjkvi = load_cjkvi_ids(Path(args.ids))
    radical_stroke, total_strokes = load_unihan(Path(args.unihan))

    stragglers = {ch for ch in local_ids if ch not in words}

    targets: set[str] = set()
    for ch in by_part:
        if addable(ch):
            targets.add(ch)
    variant_chars: set[str] = set()
    for name in ["component_variants.txt", "char_variants.txt", "jp_variants.txt", "radical_variants.txt"]:
        variant_chars.update((DATA / name).read_text(encoding="utf-8").split())
    for line in (DATA / "pinyin.tsv").read_text(encoding="utf-8").splitlines():
        ch = line.split("\t")[0]
        if (
            len(ch) == 1
            and addable(ch)
            and ch not in words
            and ch not in by_part
            and ch not in variant_chars
        ):
            targets.add(ch)
    targets.update(ch for ch in stragglers if addable(ch))
    targets -= set(words)

    new_entries: dict[str, list[str]] = {}
    sources: dict[str, str] = {}
    for ch in sorted(targets, key=ord):
        resolved = decomposition_for(ch, local_ids, cjkvi, radical_stroke)
        if resolved is None:
            new_entries[ch] = [ch]
            sources[ch] = "self"
        else:
            parts, sources[ch] = resolved
            new_entries[ch] = parts

    existing_strokes: dict[str, int] = {}
    for line in (DATA / "stoke.dat").read_text(encoding="utf-8").splitlines():
        fields = line.split("|")
        if len(fields) >= 3:
            try:
                existing_strokes[fields[1]] = int(fields[2])
            except ValueError:
                pass

    stroke_targets = by_part | set(new_entries)
    variants = load_variant_chars()

    def stroke_of(ch: str) -> int | None:
        if ch in total_strokes:
            return total_strokes[ch]
        for target in variants.get(ch, []):
            if target in total_strokes:
                return total_strokes[target]
        if ch in existing_strokes:
            return existing_strokes[ch]
        if ch in MANUAL_STROKES:
            return MANUAL_STROKES[ch]
        # Some entries carry only kRSUnicode ("radical.residual"); Unihan's
        # own convention is total = radical strokes + residual.
        if ch in radical_stroke:
            parts = radical_stroke[ch].split(".")
            if len(parts) == 2:
                try:
                    residual = int(parts[1])
                    radical_no = int(parts[0])
                except ValueError:
                    return None
                radical_char = radical_character(radical_no)
                if radical_char and radical_char in existing_strokes:
                    return existing_strokes[radical_char] + residual
        return None

    new_strokes = {
        ch: count
        for ch in sorted(stroke_targets - existing_strokes.keys(), key=ord)
        if (count := stroke_of(ch)) is not None
    }

    radical_text = (DATA / "radical.yaml").read_text(encoding="utf-8")
    if not radical_text.endswith("\n"):
        radical_text += "\n"
    radical_text += "".join(f"{ch}\t{' '.join(parts)}\n" for ch, parts in new_entries.items())
    (DATA / "radical.yaml").write_text(radical_text, encoding="utf-8")

    stoke_text = (DATA / "stoke.dat").read_text(encoding="utf-8")
    if not stoke_text.endswith("\n"):
        stoke_text += "\n"
    stoke_text += "".join(f"{ord(ch)}|{ch}|{count}\n" for ch, count in new_strokes.items())
    (DATA / "stoke.dat").write_text(stoke_text, encoding="utf-8")

    counts: dict[str, int] = {}
    for source in sources.values():
        counts[source] = counts.get(source, 0) + 1
    breakdown = ", ".join(f"{name} {count}" for name, count in sorted(counts.items()))
    print(f"entries appended: {len(new_entries)} ({breakdown})")
    print(f"stroke counts appended: {len(new_strokes)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
