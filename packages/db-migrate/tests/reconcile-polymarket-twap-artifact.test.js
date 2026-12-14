const assert = require('node:assert/strict');
const { test } = require('node:test');
const { ReconcilePolymarketTwapArtifact1797288000000 } = require('../dist/migrations/1797288000000-ReconcilePolymarketTwapArtifact');

const drop = 'SELECT count(*) INTO dropped_chunks FROM drop_chunks(target_relation, older_than => object_record.source_end)';

async function generate(definition) {
  const statements = [];
  await new ReconcilePolymarketTwapArtifact1797288000000().up({
    query: async (sql) => {
      if (sql.includes('pg_get_functiondef')) return [{ definition }];
      statements.push(sql);
    },
  });
  return statements;
}

test('protects open TWAP source intervals before removal and only seals the verified archive', async () => {
  const [guard, repair] = await generate(drop);
  assert.match(guard, /polymarket_chainlink_btcusd_twap[\s\S]*status = 'open'[\s\S]*minimum_source_timestamp < object_record.source_end[\s\S]*maximum_source_timestamp >= object_record.source_start[\s\S]*RAISE EXCEPTION/);
  assert.ok(guard.endsWith(drop));
  assert.match(repair, /artifact_id = target_id[\s\S]*record_count = 2832/);
  assert.match(repair, /status = 'removed'[\s\S]*sha256 = '[0-9a-f]{64}'/);
  assert.match(repair, /IF NOT FOUND AND EXISTS[\s\S]*RAISE EXCEPTION/);
});

test('rejects missing or ambiguous chunk removal anchors', async () => {
  for (const definition of ['', drop + drop]) {
    await assert.rejects(generate(definition), /Unexpected verified drain/);
  }
});
