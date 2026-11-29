import { MigrationInterface, QueryRunner } from 'typeorm';

export class GuardAccountPositionSnapshots1795968000000 implements MigrationInterface {
  name = 'GuardAccountPositionSnapshots1795968000000';

  public async up(queryRunner: QueryRunner): Promise<void> {
    // Independent of snapshot retention: draining history must not erase the guard.
    await queryRunner.query(`
      CREATE TABLE polymarket.account_position_snapshot_state (
        account_address text NOT NULL,
        token_id text NOT NULL,
        content_hash bytea NOT NULL CHECK (octet_length(content_hash) = 32),
        PRIMARY KEY (account_address, token_id)
      );
      GRANT SELECT, INSERT, UPDATE ON polymarket.account_position_snapshot_state
        TO capitonic_trading;
    `);
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`DROP TABLE polymarket.account_position_snapshot_state;`);
  }
}
