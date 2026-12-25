#!/usr/bin/env bash
# Запускает бинарник на пустом каталоге и проверяет ответы. Работает и в Git Bash
# на Windows. Сеть не нужна.
# Вызов: .github/smoke-binary.sh БИНАРНИК
set -euo pipefail
binary=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
dir=$(mktemp -d)
cd "$dir"
"$binary" --version
"$binary" > server.log 2>&1 &
pid=$!
finish() {
    status=$?
    kill "$pid" 2> /dev/null || true
    [[ $status == 0 ]] || cat server.log
    exit "$status"
}
trap finish EXIT

for _ in $(seq 60); do
    if curl -fsS http://127.0.0.1:9117/health 2> /dev/null; then break; fi
    sleep 1
done
echo
curl -fsS http://127.0.0.1:9117/version
echo
curl -fsS 'http://127.0.0.1:9117/torznab/api?t=caps' | grep '<searching>' > /dev/null
curl -fsS http://127.0.0.1:9117/settings | grep -i '<html' > /dev/null
curl -fsS http://127.0.0.1:9117/admin/config | grep '"listenport": 9117' > /dev/null
# Запись базы, настроек и расписания: здесь у каждой системы свои файлы.
curl -fsS http://127.0.0.1:9117/jsondb/save
echo
curl -fsS -X POST --data-binary '{"listenport": 9117, "scheduler": true}' http://127.0.0.1:9117/admin/config > /dev/null
grep '^scheduler: true' init.yaml
curl -fsS -o backup.tar.gz http://127.0.0.1:9117/admin/backup
tar -tzf backup.tar.gz | grep init.yaml
ls Data
"$binary" maintain | grep 'clean: no unreadable buckets'
if [[ ${RUNNER_OS:-} != Windows ]]; then
    kill -TERM "$pid"
    wait "$pid"
    grep 'database saved successfully' server.log
fi
echo "бинарник работает"
