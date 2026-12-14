import { MigrationInterface, QueryRunner } from 'typeorm';

export class ReconcilePolymarketTwapArtifact1797288000000 implements MigrationInterface {
  public async up(queryRunner: QueryRunner): Promise<void> {
    const [{ definition }] = await queryRunner.query(`
      SELECT pg_get_functiondef('ingester.remove_verified_drain_chunk(uuid,text,uuid)'::regprocedure) AS definition
    `);
    const anchor = 'SELECT count(*) INTO dropped_chunks';
    if (definition.split(anchor).length !== 2 || !definition.includes('FROM drop_chunks(target_relation,')) {
      throw new Error('Unexpected verified drain removal function');
    }
    await queryRunner.query(definition.replace(anchor, `IF object_record.strategy_key = 'polymarket_chainlink_btcusd_twap'
          AND EXISTS (
            SELECT 1 FROM ingester.capture_artifacts
            WHERE strategy_key = object_record.strategy_key AND status = 'open'
              AND minimum_source_timestamp < object_record.source_end
              AND maximum_source_timestamp >= object_record.source_start
          ) THEN
          RAISE EXCEPTION 'Cannot remove chunk overlapping an open Polymarket TWAP artifact';
        END IF;

        ${anchor}`));

    // SHA-256 of the archived payload hashes in source_timestamp, window_seconds order.
    await queryRunner.query(`
      DO $$
      DECLARE
        target_id CONSTANT uuid := '9e22e603-3f5a-4e7e-a0cf-94133543b2ed';
      BEGIN
        UPDATE ingester.capture_artifacts
        SET status = 'completed', completed_at = now(), updated_at = now(),
            content_sha256 = 'a4621b6a3b4dd23be914b6bb4ee2d9c103c49b9b8333aa545d2059c45190ce98'
        WHERE artifact_id = target_id AND strategy_key = 'polymarket_chainlink_btcusd_twap'
          AND status = 'open' AND record_count = 2832 AND content_sha256 IS NULL
          AND minimum_source_timestamp = '2026-11-30 12:59:59+00'
          AND maximum_source_timestamp = '2026-11-30 13:48:55+00'
          AND end_cursor = '60:1796046535000'
          AND EXISTS (
            SELECT 1 FROM ingester.drain_objects
            WHERE object_id = '1b360803-3f77-4d9b-bf43-3aa2b36e3ad5'
              AND strategy_key = 'polymarket_chainlink_btcusd_twap' AND status = 'removed'
              AND sha256 = 'e45008adeb4d12338edd169af3376937778a9fb6375c00807781807163cd0b88'
          );
        IF NOT FOUND AND EXISTS (SELECT 1 FROM ingester.capture_artifacts WHERE artifact_id = target_id) THEN
          RAISE EXCEPTION 'Polymarket TWAP artifact or archive differs from verified records';
        END IF;
      END $$;
    `);
  }

  public async down(): Promise<void> {
    throw new Error('TWAP reconciliation requires a separately approved rollback migration');
  }
}
