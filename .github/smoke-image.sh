#!/usr/bin/env bash
# Запускает образ, ждёт, пока он станет здоровым, и проверяет ответы, службу
# браузера и остановку. Сеть не нужна.
# Вызов: .github/smoke-image.sh ОБРАЗ      (ENGINE=podman — для Podman)
set -euo pipefail
engine=${ENGINE:-docker}
id=$("$engine" run -d "$1")
finish() {
    status=$?
    [[ $status == 0 ]] || "$engine" logs "$id" 2>&1 | tail -40
    "$engine" rm -f "$id" > /dev/null
    exit "$status"
}
trap finish EXIT

run() { "$engine" exec "$id" "$@"; }
for _ in $(seq 60); do
    if run curl -fsS http://127.0.0.1:9117/health 2> /dev/null; then break; fi
    sleep 1
done
echo
run curl -fsS http://127.0.0.1:9117/version
echo
run curl -fsS 'http://127.0.0.1:9117/torznab/api?t=caps' | grep '<searching>' > /dev/null
run curl -fsS http://127.0.0.1:9117/settings | grep -i '<html' > /dev/null
run ulov --version
run ulov maintain | grep 'clean: no unreadable buckets'
run flaresolverr-rust -version
run sh -c 'command -v Xvfb'

# Цветовых кодов в журнале быть не должно.
! "$engine" logs "$id" 2>&1 | grep $'\e' || exit 1

"$engine" stop -t 60 "$id" > /dev/null
[[ $("$engine" inspect --format '{{.State.ExitCode}}' "$id") == 0 ]]
"$engine" logs "$id" 2>&1 | grep 'database saved successfully'
echo "образ работает"
