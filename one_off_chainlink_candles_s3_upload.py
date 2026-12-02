#!/usr/bin/env python3
"""Copy the approved SSD Chainlink candle archive to S3; never delete sources.

Dependencies: boto3, pyarrow. Run prepare first, then upload with the same manifest:
  python one_off_chainlink_candles_s3_upload.py prepare --manifest /path/manifest.json
  python one_off_chainlink_candles_s3_upload.py upload --manifest /path/manifest.json

Only this product/bucket is supported. Original seven-day chunks are rewritten
into strict UTC daily partitions using open_timestamp; all rows and types survive. Unexpected destination objects
block upload; this script does not resolve overlapping exports or mutate databases.
Uploads use conditional PUT + SHA256, followed by full GET/hash verification.
Re-running upload verifies existing manifest objects and resumes missing ones.
"""
import argparse
import base64
import hashlib
import json
import re
from datetime import datetime, timedelta, timezone
from pathlib import Path

import boto3
import pyarrow as pa
import pyarrow.parquet as pq
import pyarrow.compute as pc
from botocore.exceptions import ClientError

PRODUCT = 'chainlink_btcusd_one_minute_candles'
BUCKET = 'capitonic'
REGION = 'eu-west-1'
ROOT = Path('/Volumes/docker-data/polymarket-bot/chainlink-one-minute-candles/verified-chunks-v1')
CONTRACT_REVISION = '4eed817c56e6f1de58de04a5b4b12235dbb0c9db'
CONTRACT_PATH = 'packages/market-data-ingester/src/strategies/drains/chainlink_one_minute_candles.rs'
TS = pa.timestamp('us', tz='UTC')
DECIMAL = pa.decimal128(38, 18)
SCHEMA = pa.schema([
    pa.field('source', pa.string(), False), pa.field('symbol', pa.string(), False),
    pa.field('open_timestamp', TS, False), pa.field('close_timestamp', TS, False),
    pa.field('provider_available_at', TS), pa.field('received_at', TS, False),
    *[pa.field(name, DECIMAL, False) for name in ('open_price', 'high_price', 'low_price', 'close_price')],
    pa.field('volume', DECIMAL), pa.field('volume_supported', pa.bool_(), False),
    *[pa.field(name, pa.string(), False) for name in ('payload_sha256', 'strategy_key', 'capture_artifact_id')],
    pa.field('ingested_at', TS, False),
])


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(path.suffix + '.tmp')
    temporary.write_text(json.dumps(value, indent=2) + '\n')
    temporary.replace(path)


def inventory():
    require(ROOT.is_dir(), f'SSD source unavailable: {ROOT}')
    files, identities, timestamps = [], set(), []
    paths = sorted(ROOT.rglob('*.parquet'))
    require(bool(paths), 'No Parquet source files')
    for path in paths:
        require(not path.is_symlink(), f'Symlink source: {path}')
        match = re.fullmatch(r'year=(\d{4})/month=(\d{2})/day=(\d{2})/[^/]+\.parquet', path.relative_to(ROOT).as_posix())
        require(match is not None, f'Unexpected source layout: {path}')
        start = datetime(*map(int, match.groups()), tzinfo=timezone.utc)
        data = path.read_bytes()
        parquet = pq.ParquetFile(pa.BufferReader(data), page_checksum_verification=True)
        require(parquet.schema_arrow.equals(SCHEMA, check_metadata=False), f'Schema mismatch: {path}')
        count, times = 0, []
        for batch in parquet.iter_batches(batch_size=5000):
            batch.validate(full=True)
            for field, column in zip(SCHEMA, batch.columns):
                require(field.nullable or column.null_count == 0, f'Unexpected null: {path}: {field.name}')
            for row in batch.to_pylist():
                opened = row['open_timestamp']
                require(start <= opened < start + timedelta(days=7), f'Row outside source chunk: {path}')
                require(opened.second == 0 and opened.microsecond == 0, f'Unaligned candle: {path}')
                require(row['close_timestamp'] == opened + timedelta(minutes=1), f'Invalid candle interval: {path}')
                require(row['source'] == 'chainlink_candlestick' and row['symbol'] == 'BTCUSD'
                        and row['strategy_key'] == 'chainlink_btcusd_one_minute_ohlc', f'Wrong product identity: {path}')
                identity = (row['symbol'], opened)
                require(identity not in identities, f'Duplicate source primary key: {identity}')
                identities.add(identity)
                times.append(opened)
            count += batch.num_rows
        require(count == parquet.metadata.num_rows, f'Row count mismatch: {path}')
        timestamps.extend(times)
        digest = sha256(data)
        files.append({'source': str(path),
                      'sha256': digest, 'bytes': len(data), 'rows': count,
                      'minimum_open_timestamp': min(times).isoformat() if times else None,
                      'maximum_open_timestamp': max(times).isoformat() if times else None})
    ordered = sorted(timestamps)
    gaps = [{'start_inclusive': (a + timedelta(minutes=1)).isoformat(), 'end_exclusive': b.isoformat(),
             'missing_minutes': int((b-a).total_seconds() // 60) - 1}
            for a,b in zip(ordered, ordered[1:]) if b-a > timedelta(minutes=1)]
    return {'product': PRODUCT, 'bucket': BUCKET, 'region': REGION, 'source_root': str(ROOT),
            'contract_revision': CONTRACT_REVISION, 'contract_path': CONTRACT_PATH,
            'partition_semantics': 'source seven-day chunks',
            'schema': str(SCHEMA), 'files': files, 'total_files': len(files),
            'total_bytes': sum(f['bytes'] for f in files), 'total_rows': len(identities),
            'empty_files': sum(f['rows'] == 0 for f in files),
            'minimum_open_timestamp': ordered[0].isoformat() if ordered else None,
            'maximum_open_timestamp': ordered[-1].isoformat() if ordered else None,
            'source_gaps': gaps, 'missing_minutes_within_observed_range': sum(g['missing_minutes'] for g in gaps)}


def list_objects(client):
    objects = {}
    for page in client.get_paginator('list_objects_v2').paginate(Bucket=BUCKET, Prefix=PRODUCT + '/'):
        for obj in page.get('Contents', []):
            objects[obj['Key']] = obj['Size']
    return objects


def check_destination(client, manifest):
    location = client.get_bucket_location(Bucket=BUCKET)['LocationConstraint']
    require(location == REGION, f'Unexpected bucket region: {location}')
    objects = list_objects(client)
    expected = {f['key']: f['bytes'] for f in manifest['files']}
    require(set(objects) <= set(expected), 'Unexpected objects under product prefix; resolve overlap before upload')
    require(all(size == expected[key] for key, size in objects.items()), 'Existing object size mismatch')
    return objects


def verify_object(client, entry):
    response = client.get_object(Bucket=BUCKET, Key=entry['key'], ChecksumMode='ENABLED')
    digest, size = hashlib.sha256(), 0
    body = response['Body']
    with body:
        for block in body.iter_chunks(chunk_size=1024*1024):
            digest.update(block)
            size += len(block)
    require(size == entry['bytes'] and response['ContentLength'] == size, 'Remote object size mismatch')
    require(digest.hexdigest() == entry['sha256'], f'Remote SHA256 mismatch: {entry["key"]}')
    checksum = response.get('ChecksumSHA256')
    require(checksum is None or checksum == base64.b64encode(digest.digest()).decode(), 'S3 checksum mismatch')
    return {'key': entry['key'], 'bytes': size, 'rows': entry['rows'], 'sha256': digest.hexdigest(),
            's3_checksum_sha256': checksum, 'etag': response.get('ETag'),
            'verified_at': datetime.now(timezone.utc).isoformat()}



def daily_tables(source_inventory):
    """Bounded to this 422k-row archive; preserve Arrow types and every column."""
    grouped = {}
    for entry in source_inventory['files']:
        data = Path(entry['source']).read_bytes()
        require(sha256(data) == entry['sha256'], 'Source changed during daily preparation')
        table = pq.ParquetFile(pa.BufferReader(data), page_checksum_verification=True).read()
        days = pc.cast(table['open_timestamp'], pa.date32())
        for day in pc.unique(days).to_pylist():
            grouped.setdefault(day, []).append(table.filter(pc.equal(days, pa.scalar(day))))
    for day in sorted(grouped):
        yield day, pa.concat_tables(grouped[day]).sort_by([('open_timestamp', 'ascending')])


def prepare_daily(source_inventory, directory):
    directory.mkdir(parents=True, exist_ok=True)
    entries = []
    for day, expected in daily_tables(source_inventory):
        path = directory / f'date={day}.parquet'
        require(not path.exists(), f'Prepared file already exists: {path}')
        pq.write_table(expected, path, compression='zstd', write_page_checksum=True)
        data = path.read_bytes()
        actual = pq.ParquetFile(pa.BufferReader(data), page_checksum_verification=True).read()
        actual.validate(full=True)
        require(actual.equals(expected), f'Daily rewrite changed rows or schema: {path}')
        digest = sha256(data)
        times = expected['open_timestamp'].to_pylist()
        entries.append({'source': str(path), 'key': f'{PRODUCT}/date={day}/{digest}.parquet',
                        'sha256': digest, 'bytes': len(data), 'rows': expected.num_rows,
                        'minimum_open_timestamp': min(times).isoformat(),
                        'maximum_open_timestamp': max(times).isoformat()})
    require(sum(e['rows'] for e in entries) == source_inventory['total_rows'], 'Daily row total mismatch')
    return {'product': PRODUCT, 'bucket': BUCKET, 'region': REGION,
            'partition_semantics': 'strict UTC calendar day of open_timestamp',
            'source_inventory': source_inventory, 'files': entries, 'total_files': len(entries),
            'total_bytes': sum(e['bytes'] for e in entries), 'total_rows': source_inventory['total_rows']}


def validate_prepared(manifest, source_inventory):
    require(source_inventory == manifest['source_inventory'], 'Source or contract changed since preparation')
    expected_days = list(daily_tables(source_inventory))
    require(len(expected_days) == len(manifest['files']), 'Daily file count changed')
    for (day, expected), entry in zip(expected_days, manifest['files']):
        data = Path(entry['source']).read_bytes()
        require(sha256(data) == entry['sha256'] and len(data) == entry['bytes'], 'Prepared file changed')
        require(entry['key'] == f'{PRODUCT}/date={day}/{sha256(data)}.parquet', 'Wrong destination key')
        actual = pq.ParquetFile(pa.BufferReader(data), page_checksum_verification=True).read()
        actual.validate(full=True)
        require(actual.equals(expected) and actual.num_rows == entry['rows'], 'Prepared rows differ from source')
    require(sum(e['rows'] for e in manifest['files']) == source_inventory['total_rows'], 'Row total mismatch')
    require(manifest['total_rows'] == source_inventory['total_rows'], 'Manifest total mismatch')
    require(manifest['total_bytes'] == sum(e['bytes'] for e in manifest['files']), 'Byte total mismatch')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('mode', choices=['prepare', 'upload'])
    parser.add_argument('--manifest', required=True, type=Path)
    parser.add_argument('--profile', default='gunnermadsen')
    args = parser.parse_args()
    source_inventory = inventory()  # Validate every byte/row again before any write to S3.
    client = boto3.Session(profile_name=args.profile, region_name=REGION).client('s3')
    if args.mode == 'prepare':
        require(not args.manifest.exists(), 'Manifest already exists; use upload or a different output path')
        manifest = prepare_daily(source_inventory, args.manifest.parent / 'prepared-daily')
        existing = check_destination(client, manifest)
        for entry in manifest['files']:
            if entry['key'] in existing:
                verify_object(client, entry)
        save(args.manifest, manifest)
        print(json.dumps({k: v for k,v in manifest.items() if k not in ('files','source_inventory')}, indent=2))
        print(f"Source gaps: {source_inventory['missing_minutes_within_observed_range']} missing minutes")
        return
    manifest = json.loads(args.manifest.read_text())
    validate_prepared(manifest, source_inventory)
    existing = check_destination(client, manifest)
    # Verify all existing bytes before adding any objects; size alone is insufficient.
    for entry in manifest['files']:
        if entry['key'] in existing:
            verify_object(client, entry)
    report_path = args.manifest.with_name(args.manifest.stem + '.upload-results.json')
    report = {'status': 'in_progress', 'manifest_sha256': sha256(args.manifest.read_bytes()),
              'bucket': BUCKET, 'product': PRODUCT, 'uploaded': 0, 'reused': 0, 'objects': []}
    save(report_path, report)
    for index, entry in enumerate(manifest['files'], 1):
        data = Path(entry['source']).read_bytes()
        require(sha256(data) == entry['sha256'], 'Source changed during upload')
        if entry['key'] not in existing:
            try:
                client.put_object(Bucket=BUCKET, Key=entry['key'], Body=data,
                                  ContentType='application/vnd.apache.parquet', IfNoneMatch='*',
                                  ChecksumSHA256=base64.b64encode(bytes.fromhex(entry['sha256'])).decode())
                report['uploaded'] += 1
            except ClientError as error:
                if error.response['ResponseMetadata']['HTTPStatusCode'] != 412:
                    raise
                report['reused'] += 1  # Concurrent identical key must still pass full GET verification.
        else:
            report['reused'] += 1
        report['objects'].append(verify_object(client, entry))
        save(report_path, report)
        print(f'{index}/{len(manifest["files"])} verified {entry["key"]}', flush=True)
    final = check_destination(client, manifest)
    require(set(final) == {f['key'] for f in manifest['files']}, 'Final destination inventory mismatch')
    report.update(status='complete', total_rows=manifest['total_rows'], total_bytes=manifest['total_bytes'],
                  completed_at=datetime.now(timezone.utc).isoformat())
    save(report_path, report)
    print(f'Complete: {report["uploaded"]} uploaded, {report["reused"]} reused; {report_path}')


if __name__ == '__main__':
    main()
