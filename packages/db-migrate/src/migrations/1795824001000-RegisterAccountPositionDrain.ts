import { MigrationInterface, QueryRunner } from 'typeorm';

const key = 'polymarket_account_position_snapshots';
const relation = 'polymarket.account_position_snapshots';
const decisionKey = 'polymarket_btc_strategy_decisions';

function replaceOnce(source: string, expected: string, replacement: string): string {
  if (source.split(expected).length !== 2) {
    throw new Error('Account position drain function baseline did not match');
  }
  return source.replace(expected, replacement);
}

async function definition(runner: QueryRunner, signature: string): Promise<string> {
  const rows: Array<{ definition: string }> = await runner.query(
    'SELECT pg_get_functiondef($1::regprocedure) AS definition',
    [signature],
  );
  if (!rows[0]?.definition) throw new Error('Required drain function is missing');
  return rows[0].definition;
}

export class RegisterAccountPositionDrain1795824001000 implements MigrationInterface {
  name = 'RegisterAccountPositionDrain1795824001000';

  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`
      SET LOCAL lock_timeout = '500ms';
      SET LOCAL statement_timeout = '30s';
      GRANT SELECT ON ${relation} TO capitonic_ingester_worker;
    `);
    let fingerprint = await definition(queryRunner,
      'ingester.verified_row_source_fingerprint(text,timestamptz,timestamptz)');
    fingerprint = replaceOnce(fingerprint,
      "          ELSE\n            RAISE EXCEPTION 'unregistered verified row drain strategy';",
      `          WHEN '${key}' THEN
            IF range_start IS NULL OR range_end IS NULL
              OR range_end <> range_start + interval '5 minutes'
              OR range_start <> date_bin('5 minutes',range_start,'1970-01-01'::timestamptz) THEN
              RAISE EXCEPTION 'account position drain requires aligned five-minute windows';
            END IF;
            RETURN QUERY SELECT count(*), encode(digest(
              coalesce(string_agg(row_json, chr(10) ORDER BY row_json), ''), 'sha256'), 'hex')
            FROM (
              SELECT to_jsonb(t)::text AS row_json FROM ${relation} t
              WHERE t.snapshot_at >= range_start AND t.snapshot_at < range_end
            ) source_rows;
          ELSE
            RAISE EXCEPTION 'unregistered verified row drain strategy';`);
    await queryRunner.query(fingerprint);

    let removal = await definition(queryRunner,
      'ingester.remove_verified_drain_rows(uuid,text,uuid)');
    removal = replaceOnce(removal,
      `OR (object_record.strategy_key <> '${decisionKey}' AND (`,
      `OR (object_record.strategy_key NOT IN ('${decisionKey}', '${key}') AND (`);
    removal = replaceOnce(removal,
      `OR (object_record.strategy_key = '${decisionKey}' AND (`,
      `OR (object_record.strategy_key IN ('${decisionKey}', '${key}') AND (`);
    removal = replaceOnce(removal,
      "          ELSE RAISE EXCEPTION 'unregistered verified row drain strategy';",
      `          WHEN '${key}' THEN
            IF object_record.source_relation IS DISTINCT FROM '${relation}'
              OR object_record.source_chunk_schema IS DISTINCT FROM 'polymarket'
              OR object_record.sha256 IS DISTINCT FROM expected_sha256
              OR object_record.row_count IS NULL OR object_record.row_count <= 0
              OR job_cutoff IS NULL
              OR job_cutoff > clock_timestamp() - interval '3 hours' THEN
              RAISE EXCEPTION 'account position drain identity or retention mismatch';
            END IF;
            PERFORM job.job_id
            FROM ingester.drain_jobs job
            JOIN ingester.drain_jobs publication_job
              ON publication_job.job_id = object_record.job_id
            WHERE job.job_id = requesting_job_id
              AND job.strategy_key = '${key}'
              AND publication_job.strategy_key = '${key}'
              AND job.status = 'running' AND job.mode = 'drain'
              AND job.dry_run = false AND job.cancel_requested_at IS NULL
              AND job.summary->'drain_storage'->>'target' = 's3'
              AND publication_job.summary->'drain_storage'->>'target' = 's3'
              AND job.summary->'drain_storage' =
                  publication_job.summary->'drain_storage'
              AND jsonb_typeof(job.summary #> '{drain_storage,s3}') = 'object'
              AND jsonb_typeof(job.summary #> '{drain_storage,s3,bucket}') = 'string'
              AND jsonb_typeof(job.summary #> '{drain_storage,s3,region}') = 'string'
              AND jsonb_typeof(job.summary #> '{drain_storage,s3,prefix}') = 'string'
              AND length(btrim(job.summary #>> '{drain_storage,s3,bucket}')) > 0
              AND length(btrim(job.summary #>> '{drain_storage,s3,region}')) > 0
              AND length(btrim(job.summary #>> '{drain_storage,s3,prefix}')) > 0
            FOR SHARE OF job, publication_job;
            IF NOT FOUND THEN
              RAISE EXCEPTION 'account position drain requires matching S3 publication';
            END IF;
            PERFORM t.snapshot_id FROM ${relation} t
            WHERE t.snapshot_at >= object_record.source_start
              AND t.snapshot_at < object_record.source_end
            ORDER BY t.snapshot_at,t.snapshot_id FOR UPDATE;
          ELSE RAISE EXCEPTION 'unregistered verified row drain strategy';`);
    removal = replaceOnce(removal,
      `        END CASE;
        IF object_record.strategy_key <> '${decisionKey}' THEN
          GET DIAGNOSTICS affected_rows = ROW_COUNT;
        END IF;`,
      `          WHEN '${key}' THEN
            WITH removed AS (
              DELETE FROM ${relation} t
              WHERE t.snapshot_at >= object_record.source_start
                AND t.snapshot_at < object_record.source_end
              RETURNING to_jsonb(t)::text AS row_json
            ) SELECT count(*), encode(digest(
              coalesce(string_agg(row_json, chr(10) ORDER BY row_json), ''), 'sha256'), 'hex')
              INTO affected_rows,current_sha256 FROM removed;
            IF affected_rows IS DISTINCT FROM object_record.row_count
              OR current_sha256 IS DISTINCT FROM object_record.source_rows_sha256 THEN
              RAISE EXCEPTION 'deleted account position contents differ from verified publication';
            END IF;
        END CASE;
        IF object_record.strategy_key NOT IN ('${decisionKey}', '${key}') THEN
          GET DIAGNOSTICS affected_rows = ROW_COUNT;
        END IF;`);
    await queryRunner.query(removal);
  }

  public async down(): Promise<void> {
    throw new Error(
      'Account position drain removal requires a separately approved restoration migration',
    );
  }
}
