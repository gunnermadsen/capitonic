const assert = require('node:assert/strict');
const { test } = require('node:test');
const { AddDrainStorageIdentity1794182400000: Migration } = require('../dist/migrations/1794182400000-AddDrainStorageIdentity');

test('storage migration preserves legacy receipts and constrains both ledgers to SSD', async () => {
  const statements = [];
  await new Migration().up({ query: async (sql) => statements.push(sql) });
  const sql = statements.join('\n');
  assert.match(sql, /SET LOCAL lock_timeout = '5s'/);
  assert.equal((sql.match(/ADD COLUMN target text NOT NULL DEFAULT 'ssd'/g) || []).length, 2);
  assert.equal((sql.match(/CHECK \(target = 'ssd'\)/g) || []).length, 2);
  assert.doesNotMatch(sql, /UPDATE ingester\.drain_objects SET|DELETE FROM|DROP TABLE|remove_verified_drain/);
  assert.match(sql, /NEW\.storage_identity := job_storage/);
  assert.match(sql, /NEW\.storage_identity IS DISTINCT FROM OLD\.storage_identity/);
  assert.match(sql, /NEW\.storage_identity IS NOT NULL[\s\S]*NEW\.storage_identity IS DISTINCT FROM job_storage/);
  assert.match(sql, /BEFORE UPDATE OF target, storage_identity ON ingester\.drain_jobs/);
  assert.match(sql, /BEFORE INSERT OR UPDATE OF job_id, target, storage_identity ON ingester\.drain_objects/);
  await assert.rejects(new Migration().down(), /separately approved/);
});
