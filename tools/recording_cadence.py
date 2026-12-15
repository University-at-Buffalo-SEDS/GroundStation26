#!/usr/bin/env python3
"""Describe timestamp spacing on one explicitly selected stream in a local CSV."""
import argparse
import csv
from dataclasses import dataclass, field
from fractions import Fraction
import json
from pathlib import Path
import sys

# Keep the reader bounds and field names identical to the station SD importer.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'backend' / 'src'))
from recording_sd_import import MAX_FIELD_BYTES, bounded_csv_lines

INVALID = object()


def unsigned(text, bits=64):
    if text is None or not text.strip():
        return None
    value = text.strip()
    if not value.isascii() or not value.isdecimal() or len(value) > 20:
        return INVALID
    number = int(value)
    return number if number < (1 << bits) else INVALID


def scaled_ticks(ticks, frequency):
    if ticks is INVALID or frequency is INVALID or frequency == 0:
        return INVALID
    if ticks is None or frequency is None:
        return None
    return Fraction(ticks * 1000, frequency)


@dataclass
class Timestamps:
    gap_ms: Fraction | None = None
    valid: int = 0
    missing: int = 0
    invalid: int = 0
    duplicate_timestamps: int = 0
    equal_adjacent: int = 0
    backward_steps: int = 0
    clock_domain_changes: int = 0
    positive_intervals: int = 0
    intervals_above_gap: int = 0
    first: Fraction | None = None
    previous: Fraction | None = None
    total_spacing: Fraction = Fraction()
    shortest: Fraction | None = None
    longest: Fraction | None = None
    seen: set = field(default_factory=set)

    def change_clock(self):
        self.previous = None
        self.seen.clear()
        self.clock_domain_changes += 1

    def add(self, value):
        if value is None or value is INVALID:
            self.invalid += int(value is INVALID)
            self.missing += int(value is None)
            self.previous = None
            return
        if self.first is None:
            self.first = value
        self.valid += 1
        if value in self.seen:
            self.duplicate_timestamps += 1
        self.seen.add(value)
        if self.previous is not None:
            delta = value - self.previous
            if delta > 0:
                self.positive_intervals += 1
                self.total_spacing += delta
                self.shortest = delta if self.shortest is None else min(self.shortest, delta)
                self.longest = delta if self.longest is None else max(self.longest, delta)
                if self.gap_ms is not None and delta > self.gap_ms:
                    self.intervals_above_gap += 1
            elif delta == 0:
                self.equal_adjacent += 1
            else:
                self.backward_steps += 1
        self.previous = value

    def summary(self):
        window_rate = None
        if (self.valid >= 2 and not (self.missing or self.invalid or self.backward_steps or self.clock_domain_changes)
                and self.previous > self.first):
            window_rate = float(Fraction((self.valid - 1) * 1000, self.previous - self.first))
        return {
            'valid': self.valid, 'missing': self.missing, 'invalid': self.invalid,
            'duplicate_timestamps': self.duplicate_timestamps, 'equal_adjacent': self.equal_adjacent,
            'backward_steps': self.backward_steps, 'clock_domain_changes': self.clock_domain_changes,
            'positive_intervals': self.positive_intervals,
            'intervals_above_gap': self.intervals_above_gap if self.gap_ms is not None else None,
            'min_positive_interval_ms': float(self.shortest) if self.shortest is not None else None,
            'max_positive_interval_ms': float(self.longest) if self.longest is not None else None,
            'mean_positive_interval_ms': (float(self.total_spacing / self.positive_intervals)
                                          if self.positive_intervals else None),
            'window_row_rate_hz': window_rate,
        }


def inspect(reader, station, sensor, gap, origin):
    header = next(reader, [])
    required = {'sender_id', 'data_type', 'received_timestamp_ms'} if station else {'sensor', 'monotonic_ms'}
    if len(header) != len(set(header)) or not required.issubset(header):
        raise ValueError('Unexpected or ambiguous CSV header for the selected format')
    resolved = bool(station and {'canonical_utc_ms', 'provenance_json'}.intersection(header))
    if resolved and not ({'canonical_utc_ms', 'provenance_json'}.issubset(header) and origin):
        raise ValueError('Resolved CSV needs provenance_json, canonical_utc_ms and explicit --origin network or sd')
    if origin and not resolved:
        raise ValueError('--origin applies only to a resolved station CSV')
    origin_counts = {'network': 0, 'sd': 0}
    ambiguous = 0
    prior_sd_clock = None
    unknown_sd_clock = 0
    columns = ('station_receipt_ms', 'packet_source_ms') if station else ('board_uptime_ms', 'board_ticks_ms')
    first, second = (Timestamps(gap) for _ in columns)
    sequence = Timestamps()
    paired_intervals = 0
    batched_receipts = 0
    repeated_sources = 0
    disagreement = 0
    comparable = 0
    selected = 0
    for row in reader:
        if not row or (not station and row[0].startswith('#')):
            continue
        if len(row) != len(header):
            raise ValueError(f'CSV row ending at line {reader.line_num} has the wrong number of fields')
        record = dict(zip(header, row))
        if station:
            if (record['sender_id'], record['data_type']) != tuple(station):
                continue
            if resolved:
                provenance = json.loads(record['provenance_json'])
                row_origin = provenance.get('origin') if isinstance(provenance, dict) else None
                if row_origin not in ('network', 'sd'):
                    raise ValueError(f'Unknown row origin at CSV line {reader.line_num}')
                origin_counts[row_origin] += 1
                if row_origin != origin:
                    continue
                ambiguous += int(provenance.get('ambiguous') is True)
            received = unsigned(record['received_timestamp_ms'])
            source = unsigned(record.get('source_timestamp_ms'))
            if origin == 'sd':
                fields = provenance.get('fields')
                clock = fields.get('time_source') if isinstance(fields, dict) else None
                identifiers = tuple(provenance.get(key) for key in ('board_id', 'boot_id', 'stream_id'))
                known = (clock in ('network', 'local') and all(isinstance(i, str) and i for i in identifiers)
                         and provenance.get('ambiguous') is not True)
                if not known:
                    unknown_sd_clock += 1
                    source = None
                else:
                    domain = (*identifiers, clock)
                    if prior_sd_clock is not None and domain != prior_sd_clock:
                        second.change_clock()
                    prior_sd_clock = domain
            if (isinstance(received, int) and isinstance(source, int)
                    and first.previous is not None and second.previous is not None):
                paired_intervals += 1
                batched_receipts += int(received == first.previous and source > second.previous)
                repeated_sources += int(received > first.previous and source == second.previous)
            first.add(received)
            second.add(source)
        else:
            if record['sensor'] != sensor:
                continue
            coarse = unsigned(record['monotonic_ms'])
            fine = scaled_ticks(unsigned(record.get('uptime_ticks')), unsigned(record.get('uptime_frequency_hz'), 32))
            first.add(coarse)
            second.add(fine)
            sequence.add(unsigned(record.get('record_sequence')))
            if isinstance(coarse, int) and isinstance(fine, Fraction):
                comparable += 1
                disagreement += int(fine // 1 != coarse)
        selected += 1
    report = {
        'format': 'station' if station else 'sd',
        'stream': {'sender_id': station[0], 'data_type': station[1]} if station else {'sensor': sensor},
        'selected_rows': selected, 'gap_above_ms': float(gap) if gap is not None else None,
        'axes': dict(zip(columns, [first.summary(), second.summary()])),
    }
    if resolved:
        report.update(format='resolved_station', origin=origin, matching_rows_by_origin=origin_counts,
                      ambiguous_selected_rows=ambiguous)
    if origin == 'sd':
        report['axes'] = {'resolved_sd_source_ms': second.summary()}
        report['unverified_source_clock_rows'] = unknown_sd_clock
    elif station:
        report['paired_clocks'] = {
            'comparable_adjacent_pairs': paired_intervals,
            'source_advanced_receipt_equal': batched_receipts,
            'receipt_advanced_source_equal': repeated_sources,
        }
    else:
        report.update({
            'tick_uptime_comparisons': comparable, 'tick_uptime_disagreements': disagreement,
            'record_sequence': {'valid': sequence.valid, 'missing': sequence.missing, 'invalid': sequence.invalid,
                                'duplicates': sequence.duplicate_timestamps, 'backward_steps': sequence.backward_steps},
        })
    return report


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('csv', type=Path)
    stream = parser.add_mutually_exclusive_group(required=True)
    stream.add_argument('--station', nargs=2, metavar=('SENDER', 'TYPE'), help='Full station CSV, exact sender and type')
    stream.add_argument('--sd', metavar='SENSOR', help='Board SD CSV, exact sensor label')
    parser.add_argument('--origin', choices=('network', 'sd'), help='Required row origin for resolved station CSVs')
    parser.add_argument('--gap-ms', type=Fraction, help='Count positive adjacent gaps strictly above this many ms')
    args = parser.parse_args(argv)
    if args.gap_ms is not None and not 0 < args.gap_ms <= 2**64:
        parser.error('--gap-ms must be positive and within the timestamp range')
    try:
        csv.field_size_limit(MAX_FIELD_BYTES)
        with args.csv.open(encoding='utf-8-sig', newline='') as source:
            report = inspect(csv.reader(bounded_csv_lines(source), strict=True), args.station, args.sd,
                             args.gap_ms, args.origin)
    except (csv.Error, UnicodeError, OSError, ValueError, RecursionError) as error:
        parser.exit(2, f'CSV audit failed: {error}\n')
    print(json.dumps(report, indent=2, allow_nan=False))


if __name__ == '__main__':
    main()
