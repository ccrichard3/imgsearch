#!/bin/bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."
PY="$PWD/.venv/bin/python"
STATE="${IMGSEARCH_HOME:-$HOME/.imgsearch}"

read_port() {
    if [[ -x "$PY" ]]; then
        "$PY" - "$STATE/config.json" <<'PYTHON'
import json
import sys

port = 57860
try:
    with open(sys.argv[1], encoding="utf-8") as f:
        port = int(json.load(f).get("port", port))
except (OSError, AttributeError, TypeError, ValueError):
    pass
print(port if 1024 <= port <= 65535 else 57860)
PYTHON
    else
        printf '57860\n'
    fi
}

prepare_env() {
    if [[ -x "$PY" ]]; then return; fi
    if [[ -e .venv || -L .venv ]]; then
        printf '%s\n' 'imgsearch 的 .venv 已损坏；请先将它改名备份，再启动以重建。' >&2
        return 1
    fi
    local base="${IMGSEARCH_PYTHON:-}"
    if [[ -z "$base" ]]; then
        if [[ -x /opt/homebrew/bin/python3.13 ]]; then base=/opt/homebrew/bin/python3.13
        elif [[ -x /usr/local/bin/python3.13 ]]; then base=/usr/local/bin/python3.13
        else base="$(command -v python3.13 || true)"
        fi
    fi
    if [[ -z "$base" ]]; then
        printf '%s\n' '找不到 Python 3.13，请先运行 brew install python@3.13。' >&2
        return 1
    fi
    local requirements=requirements.txt
    if "$base" -c 'import platform, sys; sys.exit(not (sys.platform == "darwin" and platform.machine() == "arm64" and sys.version_info[:2] == (3, 13)))'; then
        requirements=requirements-macos-arm64-py313.txt
    fi
    if ! "$base" -m venv .venv || ! "$PY" -m pip install --disable-pip-version-check -r "$requirements"; then
        if [[ -d .venv ]]; then mv .venv ".venv.failed.$(date +%Y%m%d-%H%M%S).$$"; fi
        return 1
    fi
}

mode="${1:---background}"
case "$mode" in
    --port) read_port; exit ;;
    --foreground|--background) ;;
    *) printf 'Usage: %s [--foreground|--background|--port]\n' "$0" >&2; exit 2 ;;
esac

mkdir -p -- "$STATE"
LOG="$STATE/app.log"
if [[ "${IMGSEARCH_APP:-0}" == 1 || "$mode" == --background ]]; then
    exec >>"$LOG" 2>&1
fi
prepare_env
PORT="$(read_port)"
URL="http://127.0.0.1:$PORT"

ready() { /usr/bin/curl --noproxy '*' -fsS --max-time 1 "$URL/api/index/status" >/dev/null 2>&1; }
open_browser() {
    if [[ "${IMGSEARCH_NO_BROWSER:-0}" != 1 ]]; then /usr/bin/open "$URL"; fi
}
wait_and_open() {
    local pid=$1 i
    if [[ "${IMGSEARCH_NO_BROWSER:-0}" == 1 ]]; then return; fi
    for ((i = 0; i < 1200; i++)); do
        kill -0 "$pid" 2>/dev/null || return 1
        if ready; then open_browser; return; fi
        sleep 0.5
    done
    printf 'imgsearch 未能在等待时间内启动：%s\n' "$URL" >&2
    return 1
}

if ready; then open_browser; exit; fi
if [[ "$mode" == --background ]]; then
    nohup "$PY" gui.py </dev/null &
    wait_and_open "$!"
else
    wait_and_open "$$" &
    exec "$PY" gui.py
fi
