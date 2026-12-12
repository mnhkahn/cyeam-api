#!/usr/bin/env python3
"""Offline builder for data/zuci.txt (precomputed char -> 2 phrases TSV).

Usage:
    python3 scripts/build_zuci.py \
        --level1 /path/to/level-1.txt \
        --level2 /path/to/level-2.txt \
        --dict /path/to/jieba_dict.txt \
        --overrides data/zuci_overrides.tsv \
        --output data/zuci.txt
"""

import argparse
import glob
from collections import defaultdict
from pathlib import Path

# Person names and non-Chinese POS tags are never suitable as general phrases.
NEVER_POS = {"nr", "nrfg", "nrt", "eng", "x"}
# Proper nouns (places/orgs/misc) are only used as a last resort.
PROPER_POS = {"ns", "nt", "nz"}


def is_han_word(word: str) -> bool:
    return all("\u4e00" <= ch <= "\u9fff" for ch in word)


def load_char_list(path: Path) -> list[str]:
    chars: list[str] = []
    seen: set[str] = set()
    with path.open(encoding="utf-8") as handle:
        for line in handle:
            ch = line.strip()
            if len(ch) == 1 and ch not in seen:
                seen.add(ch)
                chars.append(ch)
    return chars


def load_overrides(path: Path) -> dict[str, list[str]]:
    overrides: dict[str, list[str]] = {}
    if not path.exists():
        return overrides
    with path.open(encoding="utf-8") as handle:
        for lineno, raw in enumerate(handle, start=1):
            line = raw.strip()
            if not line or line.startswith("#"):
                continue
            parts = line.split("\t")
            if len(parts) < 2 or len(parts[0]) != 1:
                raise ValueError(f"{path}:{lineno}: expected 'char\\tword1[\\tword2]'")
            ch = parts[0]
            words = [w.strip() for w in parts[1:3] if w.strip()]
            for w in words:
                if ch not in w:
                    raise ValueError(f"{path}:{lineno}: phrase {w!r} does not contain {ch!r}")
            overrides[ch] = words
    return overrides


def main() -> None:
    parser = argparse.ArgumentParser(description="Build precomputed char -> zuci TSV.")
    parser.add_argument("--level1", required=True, type=Path)
    parser.add_argument("--level2", required=True, type=Path)
    parser.add_argument("--dict", required=True, type=Path)
    parser.add_argument("--overrides", default=Path("data/zuci_overrides.tsv"), type=Path)
    parser.add_argument("--chaizi-dir", default=Path("data/chaizi"), type=Path)
    parser.add_argument("--output", default=Path("data/zuci.txt"), type=Path)
    args = parser.parse_args()

    level1 = load_char_list(args.level1)
    level2 = load_char_list(args.level2)
    l1_set = set(level1)
    l12_set = l1_set | set(level2)

    grade_chars: set[str] = set()
    for file_path in sorted(glob.glob(str(args.chaizi_dir / "*.txt"))):
        text = Path(file_path).read_text(encoding="utf-8")
        grade_chars |= {c for c in text if "\u4e00" <= c <= "\u9fff"}

    target_chars = l12_set | grade_chars
    overrides = load_overrides(args.overrides)

    # Three quality tiers per character:
    # tier 1: 2-char common words (non-proper-noun)
    # tier 2: 3-4 char common words / idioms (non-proper-noun)
    # tier 3: 2-char proper nouns (fallback only)
    tier1: dict[str, list[tuple[float, str]]] = defaultdict(list)
    tier2: dict[str, list[tuple[float, str]]] = defaultdict(list)
    tier3: dict[str, list[tuple[float, str]]] = defaultdict(list)

    with args.dict.open(encoding="utf-8") as handle:
        for line in handle:
            parts = line.strip().split()
            if len(parts) < 2:
                continue
            word = parts[0]
            try:
                freq = int(parts[1])
            except ValueError:
                continue
            pos = parts[2] if len(parts) >= 3 else ""
            if not (2 <= len(word) <= 4) or not is_han_word(word):
                continue
            if pos in NEVER_POS:
                continue
            if not all(c in target_chars for c in word):
                continue

            all_l1 = all(c in l1_set for c in word)
            is_proper = pos in PROPER_POS
            seen_in_word: set[str] = set()
            for idx, ch in enumerate(word):
                if ch in seen_in_word:
                    continue
                seen_in_word.add(ch)
                starts_weight = 1.8 if idx == 0 else 1.0
                l1_weight = 1.2 if all_l1 else 1.0
                score = freq * starts_weight * l1_weight
                if len(word) == 2 and not is_proper:
                    tier1[ch].append((score, word))
                elif len(word) in (3, 4) and not is_proper:
                    tier2[ch].append((score, word))
                elif len(word) == 2:
                    tier3[ch].append((score, word))

    def pick_two(ch: str) -> list[str]:
        if ch in overrides:
            return overrides[ch][:2]
        chosen: list[str] = []
        for bucket in (tier1, tier2, tier3):
            candidates = sorted(bucket.get(ch, []), key=lambda item: (-item[0], item[1]))
            for _, word in candidates:
                if word not in chosen:
                    chosen.append(word)
                    if len(chosen) == 2:
                        return chosen
        return chosen

    rows: list[str] = []
    stats = {"total": 0, "two": 0, "one": 0}
    missing_l1: list[str] = []
    missing_grade: list[str] = []

    for ch in sorted(target_chars):
        words = pick_two(ch)
        if ch in l1_set and len(words) < 2:
            missing_l1.append(ch)
        if ch in grade_chars and len(words) < 2:
            missing_grade.append(ch)
        if not words:
            continue
        stats["total"] += 1
        if len(words) == 2:
            stats["two"] += 1
        else:
            stats["one"] += 1
        rows.append("\t".join([ch, *words]))

    if missing_l1 or missing_grade:
        raise SystemExit(
            f"Incomplete coverage: level1 missing={missing_l1}, grade missing={missing_grade}"
        )

    args.output.write_text("\n".join(rows) + "\n", encoding="utf-8")
    print(
        f"Wrote {args.output}: {stats['total']} chars "
        f"({stats['two']} with 2 phrases, {stats['one']} with 1 phrase), "
        f"{args.output.stat().st_size} bytes"
    )


if __name__ == "__main__":
    main()
