#!/usr/bin/env bash
# Sourced by deploy-k3s.sh. The selected releases are the entire mutation scope.

selected_processes_healthy_since() {
  kubectl -n "$NAMESPACE" exec timescaledb-0 -c timescaledb -- psql -U postgres -d polymarket -Atc \
    "SELECT process_id FROM polymarket.trading_processes WHERE enabled AND status='running'
       AND heartbeat_at >= to_timestamp($1) ORDER BY process_id"
}

migration_delta() {
  local ledger="$1" source applied extra
  shift
  source="$(find "$@" -maxdepth 1 -type f -name '[0-9]*.ts' -exec basename {} \; | cut -d- -f1 | LC_ALL=C sort)" || return 1
  applied="$(kubectl -n "$NAMESPACE" exec timescaledb-0 -c timescaledb -- psql -X -U postgres -d polymarket -Atc \
    "SELECT timestamp FROM public.$ledger ORDER BY timestamp")" || return 1
  [[ -n "$source" && -n "$applied" ]] || return 1
  extra="$(LC_ALL=C comm -23 <(echo "$applied") <(echo "$source"))" || return 1
  [[ -z "$extra" ]] || { echo "Unexpected entries in $ledger: $extra" >&2; return 1; }
  LC_ALL=C comm -13 <(echo "$applied") <(echo "$source") | paste -sd, -
}

check_migration_ledgers() {
  local main weather
  main="$(migration_delta migrations "$APP_DIRECTORY/packages/db-migrate/src/migrations" "$APP_DIRECTORY/packages/db-migrate/src/fresh-install")" || return 1
  weather="$(migration_delta weather_migrations "$APP_DIRECTORY/packages/db-migrate/src/migrations/weather")" || return 1
  if [[ "$main" != "$1" || -n "$weather" ]]; then
    echo "Migration mismatch: pending=$main weather=$weather approved=$1" >&2
    return 1
  fi
}

migration_hook_succeeded() {
  jq -e --arg revision "$1" --arg digest "$2" --arg ids "$3" '
    .phase == "Succeeded" and .operation.sync.revision == $revision and .syncResult.revision == $revision and
    any(.operation.info[]; .name == "digest" and .value == $digest) and
    any(.operation.info[]; .name == "migrations" and .value == $ids) and
    any(.syncResult.resources[]; .kind == "Job" and .hookType == "PreSync" and .hookPhase == "Succeeded")' >/dev/null
}

run_approved_migrations() {
  local revision="$1" manifest app patch state phase deadline digest
  digest="$(yq -er '.release.digest' capitonic-helm-chart/environments/production/db-migrate.yaml)" || return 1
  # Bootstrap only the manual Application on the first release, without touching other targets.
  manifest="$(REVISION="$revision" yq -o=json -N '
    select(.kind == "Application" and .metadata.name == "db-migrate") |
    .spec.source.targetRevision = strenv(REVISION)' infra/production-k3s/argocd-observation.yaml)" || return 1
  app="$(kubectl -n argocd get application db-migrate --ignore-not-found -o json)" || return 1
  if [[ -z "$app" ]]; then
    kubectl -n argocd create -f - <<<"$manifest" >/dev/null || return 1
  fi
  check_migration_ledgers "$APPROVED_MIGRATIONS" || return 1
  app="$(kubectl -n argocd get application db-migrate -o json)" || return 1
  jq -e --argjson expected "$manifest" '
    .operation == null and (.status.operationState.phase | . != "Running" and . != "Terminating") and
    .spec.syncPolicy.automated == null and .spec.sources == null and
    .spec.project == $expected.spec.project and .spec.destination == $expected.spec.destination and
    (.spec.source | del(.targetRevision)) == ($expected.spec.source | del(.targetRevision)) and
    .status.operationState.operation.sync.revision != $expected.spec.source.targetRevision' \
    <<<"$app" >/dev/null || { echo 'Migration Application is busy, already attempted, or has unexpected settings.' >&2; return 1; }
  # The resourceVersion prevents replacing a concurrent operation.
  patch="$(jq -c --arg revision "$revision" --arg digest "$digest" --arg ids "$APPROVED_MIGRATIONS" '{
    metadata:{resourceVersion:.metadata.resourceVersion},spec:{source:{targetRevision:$revision}},
    operation:{sync:{revision:$revision,prune:false},retry:{limit:0},
      info:[{name:"digest",value:$digest},{name:"migrations",value:$ids}]}
  }' <<<"$app")" || return 1
  kubectl -n argocd patch application db-migrate --type merge -p "$patch" >/dev/null || return 1
  deadline=$((SECONDS + 960))
  while (( SECONDS < deadline )); do
    state="$(kubectl -n argocd get application db-migrate -o json | jq -c '.status.operationState')" || return 1
    phase="$(jq -r --argjson request "$patch" 'select(.operation.sync.revision == $request.operation.sync.revision and
      .operation.info == $request.operation.info) | .phase' <<<"$state")" || return 1
    case "$phase" in
      Succeeded|Failed|Error|Terminating)
        jq -r '"Migration operation: \(.phase) \(.startedAt) to \(.finishedAt)"' <<<"$state"
        [[ "$phase" == Succeeded ]] || { echo 'Inspect retained migration Job and ledger.' >&2; return 1; }
        migration_hook_succeeded "$revision" "$digest" "$APPROVED_MIGRATIONS" <<<"$state" || return 1
        check_migration_ledgers "" || return 1
        return 0 ;;
    esac
    sleep 5
  done
  echo 'Migration timed out; inspect Argo operation and ledger before retry.' >&2
  return 1
}

selected_release_ready() {
  local component="$1" expected_image
  case "$component" in
    polymarket-bot)
      expected_image="$(yq -r '.image | sub("-rc\\.[0-9]+$", "")' capitonic-helm-chart/environments/production/polymarket-bot.yaml)"
      kubectl -n "$NAMESPACE" rollout status deployment/polymarket-bot --timeout=5m &&
        [[ "$(kubectl -n "$NAMESPACE" get deployment polymarket-bot -o jsonpath='{.spec.template.spec.containers[0].image}')" == "$expected_image" ]]
      ;;
    ingester)
      expected_image="$(yq -r '.image | sub("-rc\\.[0-9]+$", "")' capitonic-helm-chart/environments/production/ingester.yaml)"
      kubectl -n "$NAMESPACE" rollout status deployment/ingester-master --timeout=5m &&
        kubectl -n "$NAMESPACE" rollout status deployment/ingester-worker --timeout=5m &&
        [[ "$(kubectl -n "$NAMESPACE" get deployment ingester-master -o jsonpath='{.spec.template.spec.containers[0].image}')" == "$expected_image" ]] &&
        [[ "$(kubectl -n "$NAMESPACE" get deployment ingester-worker -o jsonpath='{.spec.template.spec.containers[0].image}')" == "$expected_image" ]]
      ;;
    grafana) kubectl -n "$NAMESPACE" rollout status deployment/grafana --timeout=5m ;;
    prometheus|loki) kubectl -n "$NAMESPACE" rollout status "statefulset/$component" --timeout=5m ;;
    alloy) kubectl -n "$NAMESPACE" rollout status daemonset/alloy --timeout=5m ;;
    cloudflared) kubectl -n "$NAMESPACE" rollout status deployment/cloudflared --timeout=5m ;;
  esac
}

deploy_selected_components() {
  local component revision snapshot started missing ready desired backfills attempt tunnel_id failed=false rollback_failed=false
  local -a selected=() deployed=() chart_options=() requested=()
  local grafana_reconciled=false desired_grafana actual_grafana
  local has_applications=false
  if [[ ",$DEPLOY_COMPONENTS," == *,ingester,* || ",$DEPLOY_COMPONENTS," == *,polymarket-bot,* ]]; then
    has_applications=true
  fi
  # Grafana is coordinated with bot credentials only when explicitly selected.
  if [[ ",$DEPLOY_COMPONENTS," == *,polymarket-bot,* && ",$DEPLOY_COMPONENTS," == *,grafana,* ]]; then
    desired_grafana="$(yq -r '.credentialRevisions.grafana // ""' capitonic-helm-chart/environments/production/grafana.yaml)" || return 70
    actual_grafana="$(kubectl -n "$NAMESPACE" get deployment grafana -o json | jq -r '.spec.template.metadata.annotations["capitonic.io/credential-revision"] // ""')" || return 70
    [[ "$desired_grafana" == "$actual_grafana" ]] || grafana_reconciled=true
  fi
  [[ -n "$DEPLOY_COMPONENTS" ]] || return 0
  IFS=, read -ra requested <<< "$DEPLOY_COMPONENTS"
  for component in "${requested[@]}"; do
    case "$component" in
      ingester|polymarket-bot|db-migrate) ;;
      grafana) [[ "$grafana_reconciled" == true ]] || selected+=("$component") ;;
      *) selected+=("$component") ;;
    esac
  done
  for component in "${requested[@]}"; do
    case "$component" in
      polymarket-bot|ingester|db-migrate|grafana|prometheus|loki|alloy|cloudflared) ;;
      *) echo "Unsupported deployment component: $component" >&2; return 64 ;;
    esac
  done

  snapshot="$(mktemp -d /run/capitonic-selected.XXXXXX)"
  chmod 0700 "$snapshot"
  for component in ${selected[@]+"${selected[@]}"}; do
    helm -n "$NAMESPACE" get manifest "$component" > "$snapshot/$component-manifest.yaml" || return 70
    helm -n "$NAMESPACE" history "$component" -o json | jq -er \
      '[.[]|select(.status=="deployed")]|last|.revision' > "$snapshot/$component-revision" || return 70
  done
  if [[ -n "${APPROVED_MIGRATIONS:-}" ]]; then
    [[ ",$DEPLOY_COMPONENTS," == *,db-migrate,* && "$APPROVED_MIGRATIONS" =~ ^[0-9]{13}(,[0-9]{13})*$ ]] || return 70
  fi
  if [[ "$has_applications" == true || ",$DEPLOY_COMPONENTS," == *,db-migrate,* ]]; then
    check_migration_ledgers "${APPROVED_MIGRATIONS:-}" || return 70
  fi
  if [[ ",$DEPLOY_COMPONENTS," == *,polymarket-bot,* ]]; then
    selected_processes_healthy_since "$(($(date -u +%s)-90))" > "$snapshot/healthy-processes-before.txt" || return 70
  fi
  if [[ ",$DEPLOY_COMPONENTS," == *,ingester,* ]]; then
    ready="$(kubectl -n "$NAMESPACE" get deployment ingester-worker -o jsonpath='{.status.readyReplicas}')" || return 70
    desired="$(kubectl -n "$NAMESPACE" exec timescaledb-0 -c timescaledb -- psql -U postgres -d polymarket -Atc \
      "SELECT count(*) FROM ingester.profiles WHERE desired_state='running'")" || return 70
    backfills="$(kubectl -n "$NAMESPACE" exec timescaledb-0 -c timescaledb -- psql -U postgres -d polymarket -Atc \
      "SELECT coalesce(sum(allocation_units),0) FROM ingester.backfill_jobs WHERE assigned_worker_id IS NOT NULL AND status IN ('running','cancel_requested')")" || return 70
    [[ "$ready" =~ ^[0-9]+$ && "$desired" =~ ^[0-9]+$ && "$backfills" =~ ^[0-9]+$ ]] || return 70
    (( ready >= desired + backfills )) || { echo 'Insufficient worker capacity for ingester rollout.' >&2; return 70; }
  fi

  local prometheus_user
  # Production asset preparation must use Kubernetes credentials, never local .env files.
  prometheus_user="$(kubectl -n "$NAMESPACE" get secret prometheus-auth -o jsonpath='{.data.username}' | base64 -d)" || return 70
  [[ -n "$prometheus_user" ]] || { echo 'Prometheus username is missing; no rollout started.' >&2; return 70; }
  PROMETHEUS_BASIC_AUTH_USER="$prometheus_user" python3 scripts/helm/bake-assets.py || return 70
  unset prometheus_user
  trap 'python3 scripts/helm/bake-assets.py --clean >/dev/null 2>&1 || true' EXIT
  # Validate every selected chart and tunnel input before the first cluster write.
  if [[ ",$DEPLOY_COMPONENTS," == *,cloudflared,* ]]; then
    tunnel_id="$(kubectl -n "$NAMESPACE" get secret cloudflare-tunnel -o jsonpath='{.data.credentials\.json}' | base64 -d | jq -r '.TunnelID // .tunnelID // .tunnel_id')" || return 70
    [[ "$tunnel_id" =~ ^[0-9a-f-]{36}$ ]] || { echo 'Cloudflare tunnel ID is invalid; no rollout started.' >&2; return 70; }
  fi
  for component in "${requested[@]}"; do
    chart_options=()
    [[ "$component" != cloudflared ]] || chart_options=(--set-string "tunnelId=$tunnel_id")
    [[ "$component" != db-migrate ]] || chart_options=(--set argoMigration=true)
    helm lint "capitonic-helm-chart/charts/$component" -f "capitonic-helm-chart/environments/production/$component.yaml" ${chart_options[@]+"${chart_options[@]}"} || return 70
    helm template "$component" "capitonic-helm-chart/charts/$component" -f "capitonic-helm-chart/environments/production/$component.yaml" ${chart_options[@]+"${chart_options[@]}"} >/dev/null || return 70
  done
  if [[ "$has_applications" == true ]]; then
    scripts/production/reconcile-application-charts.sh --preflight-only || return $?
  fi
  if [[ "$has_applications" == true ]]; then
    # Keep the same pre-rollout evidence for forward and rollback verification.
    local -x INGESTER_PROFILE_BASELINE="$snapshot/ingester-profiles.json"
    kubectl -n "$NAMESPACE" exec timescaledb-0 -c timescaledb -- psql -X -U postgres -d polymarket -Atc "
      SELECT coalesce(json_object_agg(strategy_key, json_build_object(
        'degraded', observed_state='degraded' AND health_status='degraded',
        'generation', desired_generation, 'error', last_error_code,
        'had_watermark', source_watermark IS NOT NULL)), '{}'::json)
      FROM ingester.profiles WHERE desired_state='running'" > "$INGESTER_PROFILE_BASELINE" || return 70
    jq -e 'type == "object"' "$INGESTER_PROFILE_BASELINE" >/dev/null || return 70
  fi
  echo "Preflight passed; deploying only: $DEPLOY_COMPONENTS; rollback snapshot: $snapshot"
  if [[ ",$DEPLOY_COMPONENTS," == *,polymarket-bot,* || ",$DEPLOY_COMPONENTS," == *,ingester,* || ",$DEPLOY_COMPONENTS," == *,db-migrate,* ]]; then
    scripts/production/refresh-ecr-pull-secret.sh || return $?
  fi
  if [[ -n "${APPROVED_MIGRATIONS:-}" ]]; then
    run_approved_migrations "$deployment_revision" || return 70
  fi
  started="$(date -u +%s)"
  for component in ${selected[@]+"${selected[@]}"}; do
    chart_options=()
    [[ "$component" != cloudflared ]] || chart_options=(--set-string "tunnelId=$tunnel_id")
    if deploy_chart "$component" ${chart_options[@]+"${chart_options[@]}"}; then
      deployed+=("$component")
    else
      failed=true
      break
    fi
    selected_release_ready "$component" || { failed=true; break; }
  done
  if [[ "$failed" == false && -f "$snapshot/healthy-processes-before.txt" ]]; then
    for ((attempt=0; attempt<24; attempt++)); do
      selected_processes_healthy_since "$started" > "$snapshot/healthy-processes-after.txt" || { failed=true; break; }
      missing="$(comm -23 "$snapshot/healthy-processes-before.txt" "$snapshot/healthy-processes-after.txt")"
      [[ -z "$missing" ]] && break
      sleep 5
    done
    [[ -z "${missing:-}" ]] || failed=true
  fi
  if [[ "$failed" == true ]]; then
    if [[ "${ARGO_CREDENTIAL_ROLLBACK_OWNER:-false}" == true ]]; then
      echo "Credential release failed; Argo coordinator owns the ordered rollback; preserve $snapshot." >&2
      return 71
    fi
    for ((i=${#deployed[@]}-1; i>=0; i--)); do
      component="${deployed[i]}"
      revision="$(cat "$snapshot/$component-revision")"
      helm rollback "$component" "$revision" -n "$NAMESPACE" --wait --timeout 15m || rollback_failed=true
    done
    echo "Selected rollout failed; rollback failed=$rollback_failed; preserve $snapshot." >&2
    return 71
  fi
  # Complete Helm-owned releases before application rollout.
  if [[ "$has_applications" == true ]]; then
    scripts/production/reconcile-application-charts.sh || return $?
  fi
  # Full release verification requires completed deployments.
  if [[ "$has_applications" == true ]]; then
    scripts/production/verify-production.sh || return $?
  fi
  printf 'Selected releases verified at revision %s; snapshot %s.\n' "$deployment_revision" "$snapshot"
}
