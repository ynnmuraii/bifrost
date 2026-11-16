"""Prevent aborted or frozen leases from appearing as successful low-latency seeds."""
import csv
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from seed_report import exclusion, summarize

HERE = Path(__file__).resolve().parent


def row(seed, age, **changes):
    value = {'case': 'matrix', 'loss_pct': 5, 'delay_ms': 0, 'seed': seed,
             'status': 'ok', 'source_remote_after': True, 'final_position_delivered': True,
             'pub_to_apply': {'count': 100, 'p95_ms': age, 'p99_ms': age+10}}
    value.update(changes)
    return value


class SeedReportTests(unittest.TestCase):
    def test_aborted_quantiles_remain_diagnostic_not_completed(self):
        value = row(23, 500, source_remote_after=False, status='fail')
        result = summarize({'before': [value], 'after': []})
        self.assertEqual(result['per_seed'][0]['excluded'], 'lease_aborted')
        self.assertIsNone(result['per_seed'][0]['completed_p99_ms'])
        self.assertEqual(result['per_seed'][0]['observed_p99_ms'], 510)

    def test_frozen_position_is_not_a_completed_latency_sample(self):
        self.assertEqual(exclusion(row(23, 1, final_position_delivered=False)),
                         'position_or_order_oracle_failed')

    def test_completed_medians_exclude_aborts_and_match_seed_identity(self):
        result = summarize({'before': [row(17, 20), row(23, 40)],
                            'after': [row(17, 30), row(23, 500, source_remote_after=False)]})
        self.assertEqual(result['completed_only'][2]['completed_seed_median_p95_ms'], 30)
        self.assertEqual(result['completed_only'][3]['completed_seed_median_p95_ms'], 30)
        self.assertEqual(result['matched_seeds'][1]['completed_on_both_sides'], [17])

    def test_missing_measurements_are_not_zero_latency(self):
        self.assertEqual(exclusion(row(17, 1, pub_to_apply={'count': 0})), 'no_samples')
        result = summarize({'before': [], 'after': []})
        self.assertTrue(all(item['completed_seed_median_p95_ms'] is None
                            for item in result['completed_only']))


class SeedReportCommandLineTests(unittest.TestCase):
    """The CLI must diagnose an empty cohort instead of leaving a partial report."""

    def run_cli(self, before_rows, after_rows=()):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            before, after = root / 'before.jsonl', root / 'after.jsonl'
            before.write_text(''.join(json.dumps(item) + '\n' for item in before_rows),
                              encoding='utf-8')
            after.write_text(''.join(json.dumps(item) + '\n' for item in after_rows),
                             encoding='utf-8')
            report, table = root / 'per-seed.json', root / 'per-seed.csv'
            completed = subprocess.run(
                [sys.executable, '-B', str(HERE / 'seed_report.py'), str(before), str(after),
                 '--json', str(report), '--csv', str(table)],
                capture_output=True, text=True, check=False)
            return (completed,
                    report.read_text(encoding='utf-8') if report.exists() else None,
                    table.read_text(encoding='utf-8') if table.exists() else None)

    def assert_empty_cohort_diagnosed(self, before_rows, after_rows=()):
        completed, report, table = self.run_cli(before_rows, after_rows)
        self.assertEqual(completed.returncode, 2, completed.stderr)
        self.assertIn('no matching matrix profiles', completed.stderr)
        self.assertIsNone(report, 'an empty cohort must not write a JSON report')
        self.assertIsNone(table, 'an empty cohort must not write a CSV report')

    def test_no_matching_rows_exit_two_without_outputs(self):
        self.assert_empty_cohort_diagnosed([])
        self.assert_empty_cohort_diagnosed([
            row(17, 20, loss_pct=0),
            row(23, 40, delay_ms=10),
            row(41, 30, case='stalled_reader')])

    def test_valid_cohort_writes_both_readable_reports(self):
        completed, report, table = self.run_cli(
            [row(17, 20), row(23, 40)],
            [row(17, 30), row(23, 500, source_remote_after=False, status='fail')])
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertIsNotNone(report)
        self.assertIsNotNone(table)
        document = json.loads(report)
        self.assertEqual(json.loads(completed.stdout), document)
        before = {item['seed']: item for item in document['per_seed'] if item['side'] == 'before'}
        after = {item['seed']: item for item in document['per_seed'] if item['side'] == 'after'}
        self.assertEqual(before[17]['completed_p95_ms'], 20)
        self.assertEqual(before[17]['sample_count'], 100)
        self.assertIsNone(before[17]['excluded'])
        self.assertEqual(after[17]['completed_p95_ms'], 30)
        self.assertEqual(after[23]['excluded'], 'lease_aborted')
        self.assertIsNone(after[23]['completed_p99_ms'])
        self.assertEqual(after[23]['observed_p99_ms'], 510)
        self.assertEqual(document['matched_seeds'][1]['completed_on_both_sides'], [17])
        rows = list(csv.DictReader(io.StringIO(table)))
        self.assertEqual(len(rows), 4)
        cells = {(item['side'], int(item['seed'])): item for item in rows}
        self.assertEqual(cells[('before', 17)]['completed_p95_ms'], '20')
        self.assertEqual(cells[('after', 23)]['excluded'], 'lease_aborted')
        self.assertEqual(cells[('after', 23)]['completed_p99_ms'], '')
        self.assertEqual(cells[('after', 23)]['observed_p99_ms'], '510')


if __name__ == '__main__':
    unittest.main()
