import { MigrationInterface, QueryRunner } from 'typeorm';

export class ZeroAccountPositionDrainRetention1795970400000 implements MigrationInterface {
  name = 'ZeroAccountPositionDrainRetention1795970400000';

  private async replaceCutoff(
    queryRunner: QueryRunner, previous: string, next: string,
  ): Promise<void> {
    await queryRunner.query(`SET LOCAL lock_timeout = '500ms'; SET LOCAL statement_timeout = '30s';`);
    const rows: Array<{ definition: string }> = await queryRunner.query(
      'SELECT pg_get_functiondef($1::regprocedure) AS definition',
      ['ingester.remove_verified_drain_rows(uuid,text,uuid)'],
    );
    const expected = `OR job_cutoff > ${previous} THEN
              RAISE EXCEPTION 'account position drain identity or retention mismatch';`;
    const replacement = `OR job_cutoff > ${next} THEN
              RAISE EXCEPTION 'account position drain identity or retention mismatch';`;
    const definition = rows[0]?.definition;
    if (!definition || definition.split(expected).length !== 2) {
      throw new Error('Account position drain retention baseline did not match');
    }
    // Preserve window alignment, S3 receipts, and transactional deletion verification.
    await queryRunner.query(definition.replace(expected, replacement));
  }

  public async up(queryRunner: QueryRunner): Promise<void> {
    await this.replaceCutoff(queryRunner, "clock_timestamp() - interval '3 hours'", 'clock_timestamp()');
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await this.replaceCutoff(queryRunner, 'clock_timestamp()', "clock_timestamp() - interval '3 hours'");
  }
}
