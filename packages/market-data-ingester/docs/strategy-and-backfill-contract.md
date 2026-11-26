# Ingester strategy and backfill contract

The ingester has exactly two runtime roles and exactly one backfill control plane:

- `ingester-master` owns the unversioned HTTP API, canonical request validation, deterministic sharding, assignment, lease recovery, retries, cancellation, and historical status.
- `ingester-worker` owns realtime collection and execution of leased backfill shards. Workers are horizontally scalable and advertise their exact strategy contract versions and immutable deployment provenance.

Both images are built from this package and run the same `ingester` binary with `INGESTER_MODE=master` or `INGESTER_MODE=worker`. A worker processes one backfill shard at a time. Scale throughput by adding workers, not by inventing provider-specific worker runtimes.

## Immutable system rules

1. `ingester.backfill_jobs` is the only job ledger and the only scheduling source. Request rows and shard rows live together. No strategy may add another queue, job table, schema, scheduler, worker executable, or Docker Compose service.
2. `ingester.backfill_job_events`, `ingester.backfill_artifacts`, and `ingester.workers` are the only supporting control-plane tables. Dataset tables remain domain-owned and record the canonical backfill job identifier as lineage.
3. New collection logic implements `RealtimeWorkerStrategy`, `BackfillWorkerStrategy`, or both. A stable strategy key identifies the data product. Contract and request-schema versions change only for a necessary, documented incompatibility.
4. Backfill request bodies are generic: strategy key, time range, strategy-owned parameters, and an optional worker or deployment selector. The master derives the idempotency hash from the canonical validated request.
5. Sharding belongs to `BackfillWorkerStrategy::plan_shards`. It must be deterministic and provider-aware. Realtime strategies are never sharded.
6. Workers never select or mutate queued work directly. They register capabilities, heartbeat, request an assignment from the master, maintain the lease, and report a verified outcome or a fixed failure classification.
7. A job is complete only after the strategy verifies persisted coverage. A lost lease cannot commit or report completion. Expired leases are recovered by the master and either retried, failed at the attempt limit, or cancelled.
8. Strategy deployment is additive: deploy a new `ingester-worker` image under a deployment identifier, wait for registration, optionally target that deployment through the API, then retire old workers after their leases drain.
9. Historical legacy tables remain read-only until every row and lineage record has been reconciled in the canonical ledger. They are not scheduling inputs and must not be deleted as part of strategy work.

## Worker allocation contract

- Realtime strategies are not sharded, and an `ingester-worker` may own at most one current realtime strategy lease.
- Every worker registers allocation contract version 1, a positive capacity-unit budget, and a realtime-slot limit of exactly one.
- Scheduling weights and isolation classes are execution metadata. They do not change dataset, request, checkpoint, or streaming contract versions.
- Realtime profile acquisition and backfill assignment lock the same `ingester.workers` row before evaluating current unexpired leases. Capacity validation and lease mutation commit in the same transaction.
- Polymarket orderbooks and Binance spot L2 are latency-critical realtime workloads and cannot share a worker with a backfill shard. Standard realtime workloads may share only when the combined allocation fits the worker budget.
- PMXT Polymarket orderbook archive work is exclusive. Heavy and exclusive backfills cannot be admitted when their allocation would exceed capacity.
- Capacity rejection leaves a backfill shard queued and does not stop, disable, or mutate a realtime strategy. Expired or released leases restore capacity automatically.
- `ingester.backfill_jobs` remains the sole job ledger, `ingester-master` remains the sole backfill scheduler/API, and `ingester-worker` remains the sole worker runtime.
- The gRPC outbound stream, provider collection paths, canonical persistence, and strategy-owned deterministic sharding are outside this allocation contract and remain unchanged.

## Canonical dataset contract

A strategy identifies how data is collected; it does not define the data model. Every strategy is bound to exactly one `DatasetKey` in `strategies/datasets.rs`. Compatible realtime and backfill strategies bind to the same dataset. A strategy must not define an alternative dataset identity because its transport, provider endpoint, or execution mode differs.

The authoritative dataset definitions live in `domain/dataset.rs`. Each definition fixes:

- the stable dataset key and contract version;
- the canonical `market_data` table;
- the observation's natural identity; and
- the complete persisted field vocabulary.

Source-specific parsers may use private wire types, but normalized records shared by strategies live in the domain contract. Persistence projections may temporarily target a legacy table while a dataset is being reconciled, but that table is not another contract and must not change the canonical model. Changing a canonical field, natural key, or meaning requires an intentional contract-version change and compatibility review.

Realtime and backfill remain separate strategy implementations. They must normalize equivalent source observations to the same dataset contract. `strategy_key` is lineage, not record identity, so records collected through different modes can converge and deduplicate on the dataset natural key.

Direct Chainlink Data Streams reports and PMData reference-price archive rows are separate products even when their timestamps and prices coincide. Direct realtime and direct archive backfill strategies bind to `ChainlinkBtcusdReferencePrices` and persist only through the shared direct repository into `market_data.chainlink_btcusd_reference_prices`. The PMData backfill binds to `PmdataChainlinkBtcusdReferencePrices` and persists only through the PMData repository into `market_data.pmdata_chainlink_btcusd_reference_prices`. Neither strategy may substitute another strategy key, write the other product's table, or issue its own insert SQL.

Historical drain tools are copy-only. They normalize source rows to the exact canonical table-shaped Parquet contract, keep provider products separate, and record complete row accounting and file hashes. They never delete, update, rename, or truncate source relations. A legacy table may be removed only by a guarded migration after the final archive watermark and manifest validation are established.

## Drain API

Send `Authorization: Bearer <admin-token>` with every drain request. Submit work with `POST /drains`; the remaining endpoints list jobs, inspect one job or its events, cancel an active job, or retry a failed or cancelled job that has attempts remaining:

- `POST /drains`
- `GET /drains`
- `GET /drains/{job_id}`
- `GET /drains/{job_id}/events`
- `POST /drains/{job_id}/cancel`
- `POST /drains/{job_id}/retry`

A submission must contain `strategy_key`, `cutoff`, `mode`, and `dry_run`; `execution` is optional. `mode: "reconcile"` publishes verified Parquet without removing source data. `mode: "drain"` removes only verified, closed Timescale chunks through the allowlisted database function after source parity is checked. Set `dry_run: true` to preview eligible chunks without publishing or removing data. Both `mode` and `dry_run` are required; omitting either is rejected. Only one queued or running drain job per strategy is allowed.

`target` is optional and defaults to `"ssd"`. Set `target: "s3"` to use the configured S3 destination. Production rejects SSD requests; local defaults remain unchanged. For a bounded S3 copy, submit `mode: "reconcile"` with an inclusive `start` and exclusive `cutoff` (UTC timestamps). Only complete, closed source chunks or row windows contained in that interval are exported. Source rows are retained. Omit `start` for move jobs and SSD jobs. Dry runs do not upload or remove source data.

Jobs persist the selected target and S3 bucket, region, and dataset prefix inside the existing `summary.drain_storage` JSON field. The chart supplies one `INGESTER_DRAIN_S3` configuration per environment. Retry uses the admitted destination even if configuration later changes. Worker staging paths and deployment identifiers are not part of that binding. Credentials are resolved separately by the AWS SDK and never stored in the job or receipt.

S3 support requires no database migration. The existing job summary retains the admitted destination through completion and retries. Receipts retain their existing uniqueness by strategy and source chunk, and resolve their destination through their owning job. S3 keys are derived from the persisted prefix, receipt relative path, and SHA-256; no separate object-key column is added. Historical jobs without destination metadata are interpreted as SSD. An existing publication bound to another destination is rejected, rather than creating a second receipt or relabeling it. Replace old workers before submitting S3 jobs: old binaries do not interpret the S3 job metadata.


S3 publication uses conditional writes and full remote SHA-256/size verification, not ETag-as-checksum. Large files use sequential, file-streamed multipart uploads with at most 10,000 parts; failures and cancellation attempt bounded abort. Bucket provisioning must configure incomplete-multipart expiration for uploads orphaned by process crashes. After publication, the adapter downloads verified bytes for existing source-parity checks. Only then may the existing guarded removal functions run. Upload, verification, or removal failure cannot complete the move; source data remains unless its guarded removal already committed. A retry reuses matching remote objects and rejects conflicting bytes without overwriting them.

S3 failures use the existing structured drain logs, job-state metrics, and bounded job retries. The provisioned S3 drain alert reports admission and execution failures through Loki. Ingestion continues independently. Exhausted jobs require a new submission after the cause is corrected; no new retry scheduler is introduced.

S3 staging is isolated by job and lease and cleaned after execution. Each sequential archive releases its local materialization after processing. The adapter does not migrate SSD history, provision buckets, or modify training/backfill archive readers. Filesystem-only consumers require a verified download or separately scoped S3 read support before consuming S3 archives.

The chart configures Oregon (`us-west-2`) with an empty bucket by default. Configure the bucket only after bucket/access provisioning and live validation are explicitly authorized. `drainS3Credentials.secretName` may reference a provisioned Kubernetes Secret with `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and optional `AWS_SESSION_TOKEN`; otherwise the SDK credential chain is used. Secret values stay in the existing secret provisioning path. Production/Ireland configuration and live rollout remain separate operations.

`execution` may specify either `required_worker_id` or `required_deployment`, never both. Each registered drain enforces its configured retention days; the Binance one-second candle drain retains one day, while Binance spot L2 snapshots and Polymarket orderbooks allow zero days. A cutoff removes only chunks whose end is at or before that time; the active chunk remains in PostgreSQL. The Polygon oracle drain also preserves the chunk containing its latest durable fact for realtime cursor recovery. One-off historical drain scripts remain copy-only and require a separately approved migration for source removal.

## API

All control endpoints except health and metrics require the administrative bearer token.

- `GET /strategy/all`
- `GET /strategy/{strategy_key}`
- `POST /backfills`
- `GET /backfills`
- `GET /backfills/{job_id}`
- `GET /backfills/{job_id}/events`
- `POST /backfills/{job_id}/cancel`
- `POST /backfills/{job_id}/retry`
- `GET /workers` (existing full JSON response by default)
  - `?view=compact` returns `{workers: [...]}` with worker identity, lifecycle state,
    heartbeat freshness, capacity, realtime assignments, and backfill jobs containing
    their assigned shards. Idle and stale registered workers remain visible; assignments
    retain the existing current-lease filtering. Realtime assignments are not sharded.
  - `?format=yaml` returns indented `application/yaml`; `format=json` is the default.
    Format and view are independent: use `/workers?view=compact&format=yaml` for the
    compact hierarchy. Unsupported format or view values return HTTP 400.
  - Compact backfill `job_id` identifies the parent request; each nested `shard_id`
    identifies the assigned job record, with its `shard_key` and status. A job split
    across workers appears under each worker with only that worker's current shards.

Internal worker endpoints are under `/internal/workers/...` and are not strategy-specific.

## Adding a strategy

Add collection logic and its tests inside this package, register it in the single registry, use existing dataset tables or a migration limited to the dataset itself, and rebuild the two ingester images. Scheduling happens only by calling `POST /backfills`. A strategy change must never add a backfill migration, queue, planner binary, image, or Compose file.

### RTDS envelope compatibility and continuity intervals

The shared Chainlink RTDS decoder permits additive top-level envelope metadata while retaining required envelope fields and strict reference/TWAP payload validation. A body-only or malformed provider response is not a successful observation; decode failures report bounded envelope key names without logging payload values.

`polymarket_twap_transport_gap` retains its existing continuity-alert meaning. Its interval starts at the earliest available persisted 30/60-second TWAP source frontier and ends at failure detection, rather than spanning the connection lifetime. The structured `interval_basis=last_persisted_source_to_detection` field identifies this conservative uncertainty interval. It is neither measured outage duration nor proof that every observation in the interval was lost; it also does not measure subsequent reconnect downtime. Empty checkpoints and nonpositive intervals do not create a gap. Existing historical records are unchanged.

### Drain target adapters

`DrainTargetAdapter` owns destination preflight, publication, integrity verification, and verified local materialization. The worker supplies one adapter and a separate staging directory through `DrainContext`. Dataset strategies retain source selection, serialization, retention, and guarded removal. The filesystem adapter preserves atomic installation and directory synchronization. Receipt state remains owned by existing drain persistence; an adapter cannot remove database data or complete a job. Both chunk and row drains use the shared publication and materialization paths.
