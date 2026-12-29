import { MigrationInterface, QueryRunner } from 'typeorm';

const targets = [
  ['market_data', 'binance_spot_btcusdt_one_second_ohlcv'],
  ['market_data', 'polymarket_chainlink_btcusd_twap'],
  ['polymarket', 'btc_five_minute_orderbook_snapshots'],
] as const;

export class SuspendMarketDataCompression1798503540000 implements MigrationInterface {
  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`SET LOCAL lock_timeout = '500ms'; SET LOCAL statement_timeout = '10s';`);

    const jobIds: number[] = [];
    for (const [schema, table] of targets) {
      const jobs = await queryRunner.query(
        `SELECT j.job_id, j.scheduled, s.job_status
         FROM timescaledb_information.jobs j
         LEFT JOIN timescaledb_information.job_stats s USING (job_id)
         WHERE j.proc_schema = '_timescaledb_functions'
           AND j.proc_name = 'policy_compression'
           AND j.hypertable_schema = $1 AND j.hypertable_name = $2`,
        [schema, table],
      );
      if (jobs.length !== 1) {
        throw new Error(`Expected one compression policy for ${schema}.${table}, found ${jobs.length}`);
      }
      if (jobs[0].job_status === 'Running') {
        throw new Error(`Compression is running for ${schema}.${table}`);
      }
      if (jobs[0].scheduled) jobIds.push(jobs[0].job_id);
    }

    for (const jobId of jobIds) {
      const [job] = await queryRunner.query(
        'SELECT scheduled FROM public.alter_job($1, scheduled => false)',
        [jobId],
      );
      if (job?.scheduled !== false) {
        throw new Error(`Failed to suspend compression job ${jobId}`);
      }
    }
  }

  public async down(): Promise<void> {
    throw new Error('Resuming compression requires a separately approved migration');
  }
}
