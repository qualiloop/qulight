#!/usr/bin/env bash
# Disposable local-only Langfuse fixture, following the v4.94.0 compose layout.
set -eu
umask 077
if [ ! -e lf-seed.env ]; then
 printf 'PUBLIC=pk-lf-%s\nPRIVATE=sk-lf-%s\nPW=%s\n' "$(openssl rand -hex 16)" "$(openssl rand -hex 16)" "$(openssl rand -hex 24)" >lf-seed.env
fi
set -a
source lf-seed.env
set +a
if [ ! -e upstream.yml ];then
 curl -fsSL https://raw.githubusercontent.com/langfuse/langfuse/v4.94.0/docker-compose.yml -o upstream.yml
fi
echo 'a1abd7f9985171529fc61e473bbf447dfb49f3cc1c49a8573fca0427d86357ee  upstream.yml' | sha256sum --check
cat >local.yml <<'YML'
services:
  langfuse-worker:
    ports: !reset []
    environment:
      TELEMETRY_ENABLED: "false"
  langfuse-web:
    ports: !reset []
    environment:
      TELEMETRY_ENABLED: "false"
      LANGFUSE_INIT_ORG_ID: demo
      LANGFUSE_INIT_ORG_NAME: demo
      LANGFUSE_INIT_PROJECT_ID: demo
      LANGFUSE_INIT_PROJECT_NAME: demo
      LANGFUSE_INIT_PROJECT_PUBLIC_KEY: ${PUBLIC}
      LANGFUSE_INIT_PROJECT_SECRET_KEY: ${PRIVATE}
      LANGFUSE_INIT_USER_EMAIL: local@example.invalid
      LANGFUSE_INIT_USER_NAME: demo
      LANGFUSE_INIT_USER_PASSWORD: ${PW}
  langfuse-ai-gateway:
    ports: !reset []
  clickhouse:
    ports: !reset []
  minio:
    ports: !reset []
  redis:
    ports: !reset []
  postgres:
    ports: !reset []
YML
# The upstream compose file uses moving tags. Replay the seven images we measured.
printf 'services:\n' >pinned.yml
while read -r name image; do
  service=${name#/qlc-lf-}
  printf '  %s:\n    image: %s\n' "${service%-1}" "$image" >>pinned.yml
done <results/langfuse-digests.txt
test "$(wc -l <results/langfuse-digests.txt)" -eq 7
dc(){ docker compose -p qlc-lf -f upstream.yml -f local.yml -f pinned.yml "$@"; }
ch(){ docker exec -i qlc-lf-clickhouse-1 bash -c 'export CLICKHOUSE_PASSWORD; exec clickhouse-client --user "$CLICKHOUSE_USER" "$@"' _ "$@"; }
address(){
 BASE=http://$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' qlc-lf-langfuse-web-1):3000
 AUTH="Basic $(printf '%s:%s' "$PUBLIC" "$PRIVATE"|base64 -w 0)"
 export BASE AUTH
}
if [ "${1-}" = up ];then
 dc up -d
 address
 for n in {1..180};do
  if curl -fsS "$BASE/api/public/health" 2>/dev/null;then break; fi
  sleep 2
 done
 curl -fsS "$BASE/api/public/health" >raw/langfuse-health.json
 venv/bin/python -c 'import json; assert json.load(open("raw/langfuse-health.json"))["version"] == "4.101.0"'
 ch -q 'show tables' >lf-tables
 echo READY
fi
