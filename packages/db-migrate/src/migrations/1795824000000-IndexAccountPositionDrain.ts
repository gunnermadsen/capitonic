import { MigrationInterface, QueryRunner } from 'typeorm';

export class IndexAccountPositionDrain1795824000000 implements MigrationInterface {
  name = 'IndexAccountPositionDrain1795824000000';
  transaction = false;

  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`
      CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_poly_account_position_snapshots_drain_time
      ON polymarket.account_position_snapshots (snapshot_at, snapshot_id);
    `);
    const rows: Array<{ valid: boolean }> = await queryRunner.query(`
      SELECT indisvalid AND indisready AND
        pg_get_indexdef(indexrelid) =
          'CREATE INDEX idx_poly_account_position_snapshots_drain_time ON polymarket.account_position_snapshots USING btree (snapshot_at, snapshot_id)'
        AS valid
      FROM pg_index
      WHERE indexrelid = 'polymarket.idx_poly_account_position_snapshots_drain_time'::regclass;
    `);
    if (!rows[0]?.valid) {
      throw new Error('Account position drain index is invalid or has an unexpected definition');
    }
  }

  public async down(): Promise<void> {
    throw new Error('Account position drain index removal requires a separately approved migration');
  }
}
