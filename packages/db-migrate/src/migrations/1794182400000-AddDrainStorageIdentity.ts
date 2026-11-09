import { MigrationInterface, QueryRunner } from 'typeorm';

export class AddDrainStorageIdentity1794182400000 implements MigrationInterface {
  name = 'AddDrainStorageIdentity1794182400000';

  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`
      SET LOCAL lock_timeout = '5s';
      ALTER TABLE ingester.drain_jobs
        ADD COLUMN target text NOT NULL DEFAULT 'ssd',
        ADD COLUMN storage_identity jsonb,
        ADD CONSTRAINT chk_drain_job_target CHECK (target = 'ssd'),
        ADD CONSTRAINT chk_drain_job_storage_identity CHECK (
          storage_identity IS NULL OR (
            jsonb_typeof(storage_identity) = 'object'
            AND COALESCE(jsonb_typeof(storage_identity->'filesystem_root') = 'string', false)
            AND COALESCE(storage_identity->>'filesystem_root' LIKE '/%', false)
          )
        );
      ALTER TABLE ingester.drain_objects
        ADD COLUMN target text NOT NULL DEFAULT 'ssd',
        ADD COLUMN storage_identity jsonb,
        ADD CONSTRAINT chk_drain_object_target CHECK (target = 'ssd');

      CREATE FUNCTION ingester.guard_drain_job_storage_identity() RETURNS trigger
      LANGUAGE plpgsql SET search_path = pg_catalog, ingester AS $$
      BEGIN
        IF NEW.target IS DISTINCT FROM OLD.target
           OR NEW.storage_identity IS DISTINCT FROM OLD.storage_identity THEN
          RAISE EXCEPTION 'drain job storage identity is immutable';
        END IF;
        RETURN NEW;
      END;
      $$;
      CREATE TRIGGER guard_drain_job_storage_identity
        BEFORE UPDATE OF target, storage_identity ON ingester.drain_jobs
        FOR EACH ROW EXECUTE FUNCTION ingester.guard_drain_job_storage_identity();

      CREATE FUNCTION ingester.guard_drain_object_storage_identity() RETURNS trigger
      LANGUAGE plpgsql SET search_path = pg_catalog, ingester AS $$
      DECLARE job_target text; job_storage jsonb;
      BEGIN
        SELECT target, storage_identity INTO STRICT job_target, job_storage
          FROM ingester.drain_jobs WHERE job_id = NEW.job_id;
        IF TG_OP = 'INSERT' THEN
          NEW.target := job_target;
          NEW.storage_identity := job_storage;
        ELSE
          IF NEW.target IS DISTINCT FROM OLD.target
             OR NEW.storage_identity IS DISTINCT FROM OLD.storage_identity THEN
            RAISE EXCEPTION 'drain receipt storage identity is immutable';
          END IF;
          IF NEW.target IS DISTINCT FROM job_target
             OR (NEW.storage_identity IS NOT NULL
                 AND NEW.storage_identity IS DISTINCT FROM job_storage) THEN
            RAISE EXCEPTION 'drain receipt and job storage identities differ';
          END IF;
        END IF;
        RETURN NEW;
      END;
      $$;
      CREATE TRIGGER guard_drain_object_storage_identity
        BEFORE INSERT OR UPDATE OF job_id, target, storage_identity ON ingester.drain_objects
        FOR EACH ROW EXECUTE FUNCTION ingester.guard_drain_object_storage_identity();
    `);
  }

  public async down(): Promise<void> {
    throw new Error('Drain storage identity rollback requires a separately approved migration; preserve archive provenance');
  }
}
