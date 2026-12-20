#!/usr/bin/env python3
"""Check feature-matrix consistency and agreement with package configuration.

This gate does not prove that listed features are implemented.
"""
from __future__ import annotations

import argparse
import json
import re
from pathlib import Path

REQUIRED = [
    'PDF ingestion', 'DOCX ingestion', 'XLSX ingestion', 'URL import',
    'YouTube transcript import', 'Audio transcription', 'Audio overview/TTS',
    'Studio reports', 'Studio flashcards/quizzes', 'Notebook export/import',
    'Desktop smoke', 'DB doctor',
]
FORMAT_NAMES = {'.appimage': 'appimage', '.deb': 'deb', '.rpm': 'rpm'}


def _table_cells(line: str) -> list[str]:
    """Split Markdown cells and tolerate superfluous empty edge cells."""
    return [cell.strip() for cell in line.strip().strip('|').split('|')]


def _declared_statuses(text: str) -> set[str] | None:
    match = re.search(r'^\s*Status terms:.*$', text, re.IGNORECASE | re.MULTILINE)
    if not match:
        return None
    return {term.lower() for term in re.findall(r'`([^`]+)`', match.group(0))}


def validate(root: Path, matrix_text: str | None = None) -> list[str]:
    failures: list[str] = []
    matrix_path = next((path for path in (root / 'docs/CURRENT_FEATURE_MATRIX.md',
                                           root / 'CURRENT_FEATURE_MATRIX.md') if path.is_file()), None)
    if matrix_text is None:
        if matrix_path is None:
            return ['missing CURRENT_FEATURE_MATRIX.md']
        matrix_text = matrix_path.read_text(errors='replace')
    if not matrix_text.strip():
        failures.append('empty CURRENT_FEATURE_MATRIX.md')

    for item in REQUIRED:
        if item.lower() not in matrix_text.lower():
            failures.append(f'feature matrix missing: {item}')

    statuses = _declared_statuses(matrix_text)
    if not statuses:
        failures.append('matrix does not declare a status vocabulary')

    rows: list[tuple[str, str, str]] = []
    in_table = False
    for line_number, line in enumerate(matrix_text.splitlines(), start=1):
        stripped = line.strip()
        if not stripped.startswith('|'):
            continue
        # A table row must open with exactly one pipe and close with exactly one.
        # `|| Feature | ...` is malformed (it yields an empty leading cell) and must
        # fail rather than be silently tolerated.
        if stripped.startswith('||') or stripped.endswith('||'):
            failures.append(
                f'malformed matrix row at line {line_number}: row must start and end with a single pipe'
            )
            continue
        cells = _table_cells(line)
        if not cells or all(not cell for cell in cells):
            continue
        if cells[0].lower() == 'feature' and cells[1].lower() == 'status':
            in_table = True
            continue
        if not in_table:
            continue
        # A separator row is `|---|---|---|`. An EMPTY Feature cell is NOT a
        # separator: `set('') <= {'-', ':'}` is true, so the emptiness check
        # must require a non-empty cell before treating it as a separator.
        if cells[0] and set(cells[0]) <= {'-', ':'}:
            continue
        if len(cells) != 3:
            failures.append(
                f'matrix row at line {line_number} must have exactly Feature, Status, and Runtime truth cells: {cells[0]}'
            )
            continue
        feature, status, evidence = cells
        if not feature.strip():
            failures.append(f'matrix row at line {line_number} has an empty Feature cell')
            continue
        rows.append((feature, status, evidence))
        if statuses and status.lower() not in statuses:
            failures.append(f'unknown status for {feature}: {status}')
        if not evidence.strip():
            failures.append(f'empty runtime-truth/evidence cell for {feature}')
    if not rows:
        failures.append('matrix has no parseable feature rows')

    package_rows = [(feature, evidence) for feature, _status, evidence in rows
                    if 'installer' in feature.lower() and 'package' in feature.lower()]
    if len(package_rows) != 1:
        failures.append(f'expected exactly one installer package matrix row, found {len(package_rows)}')
    else:
        package_claim = package_rows[0][1].lower()
        config_path = root / 'src-tauri/tauri.conf.json'
        gate_path = root / 'validation/gloss_installer_smoke_gate.py'
        try:
            config = json.loads(config_path.read_text())
            targets = config.get('bundle', {}).get('targets', [])
            targets = [targets] if isinstance(targets, str) else targets
            configured = {str(target).lower() for target in targets}
            gate_text = gate_path.read_text()
            unsupported_match = re.search(r'"unsupported_profiles"\s*:\s*\[([^]]*)\]', gate_text)
            if not unsupported_match:
                failures.append('installer gate does not declare unsupported_profiles')
                unsupported: set[str] = set()
            else:
                unsupported = {value.lower() for value in re.findall(r'"([^"]+)"', unsupported_match.group(1))}
            if not configured:
                failures.append('bundle targets are missing from tauri.conf.json')
            for suffix, profile in FORMAT_NAMES.items():
                if suffix not in package_claim:
                    continue
                claimed_unsupported = 'unsupported' in package_claim and profile in unsupported
                config_supports = profile in configured
                gate_supports = profile not in unsupported
                if config_supports != gate_supports:
                    failures.append(f'installer gate and tauri config disagree about {suffix} support')
                if config_supports and claimed_unsupported:
                    failures.append(f'matrix marks configured package format {suffix} unsupported')
                if not config_supports and not claimed_unsupported:
                    failures.append(f'matrix claims unsupported package format {suffix} without marking it unsupported')
            for target in configured:
                if target in FORMAT_NAMES.values() and FORMAT_NAMES.keys():
                    suffix = next((suffix for suffix, name in FORMAT_NAMES.items() if name == target), None)
                    if suffix and suffix not in package_claim and not (target == 'appimage' and 'appimage' in package_claim):
                        failures.append(f'matrix installer row omits configured package format {suffix}')
        except (OSError, json.JSONDecodeError, TypeError) as error:
            failures.append(f'cannot validate installer configuration agreement: {error}')
    return failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--repo', default='.')
    args = parser.parse_args()
    failures = validate(Path(args.repo))
    print(json.dumps({'ok': not failures, 'scope': 'matrix_consistency_and_config_agreement',
                      'failures': failures}, indent=2))
    return 0 if not failures else 1


if __name__ == '__main__':
    raise SystemExit(main())
