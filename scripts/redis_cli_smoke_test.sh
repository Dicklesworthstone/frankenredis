#!/usr/bin/env bash
# redis-cli compatibility smoke test for FrankenRedis
# Starts a FrankenRedis server, runs redis-cli commands, verifies outputs.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
REDIS_CLI="${REDIS_CLI-$PROJECT_ROOT/legacy_redis_code/redis/src/redis-cli}"
if [[ -z "${FR_BIN+x}" ]]; then
    FR_BIN="$PROJECT_ROOT/target/release/frankenredis"
    if [[ ! -x "$FR_BIN" ]]; then
        FR_BIN="$PROJECT_ROOT/target/debug/frankenredis"
    fi
fi
MODE=strict
while (( $# )); do
    case "$1" in
        --help) echo "Usage: $0 [--bin FILE] [--redis-cli FILE] [--mode strict|hardened]"; exit 0 ;;
        --bin|--redis-cli|--mode)
            if (( $# < 2 )); then echo "Missing value for $1" >&2; exit 2; fi
            case "$1" in
                --bin) FR_BIN="$2" ;;
                --redis-cli) REDIS_CLI="$2" ;;
                --mode) MODE="$2" ;;
            esac
            shift 2 ;;
        *) echo "Unexpected argument: $1" >&2; exit 2 ;;
    esac
done
if [[ "$MODE" != strict && "$MODE" != hardened ]]; then
    echo "Expected strict or hardened mode" >&2
    exit 2
fi
for binary in "$FR_BIN" "$REDIS_CLI"; do
    if [[ ! -f "$binary" || ! -x "$binary" ]]; then
        echo "Missing or non-executable binary: $binary" >&2
        exit 2
    fi
done
[[ "$FR_BIN" = /* ]] || FR_BIN="$PWD/$FR_BIN"
[[ "$REDIS_CLI" = /* ]] || REDIS_CLI="$PWD/$REDIS_CLI"
unset REDISCLI_AUTH
umask 077
WORK=$(mktemp -d "${TMPDIR:-/tmp}/fr-redis-cli.XXXXXXXX")
echo "Working directory: $WORK"
cd "$WORK" || exit 2
TIMEOUT=$(command -v timeout || command -v gtimeout) || {
    echo "timeout or gtimeout is required" >&2
    exit 2
}
cli_version=$("$TIMEOUT" 5 "$REDIS_CLI" --version)
if [[ "$cli_version" != "redis-cli 7.2.4" && "$cli_version" != "redis-cli 7.2.4 "* ]]; then
    echo "Expected redis-cli 7.2.4, found $cli_version" >&2
    exit 2
fi
server_help=$("$TIMEOUT" 5 "$FR_BIN" --help)
if [[ "$server_help" != frankenredis* ]]; then
    echo "Expected a FrankenRedis server" >&2
    exit 2
fi
echo "$cli_version, mode=$MODE"
PORT=$(python3 -B -c 'import socket
with socket.socket() as sock:
    sock.bind(("127.0.0.1", 0))
    print(sock.getsockname()[1])')
PASS=0
FAIL=0
TOTAL=0

SERVER_PID=""
cleanup() {
    if [[ -n "${SERVER_PID:-}" ]]; then
        if kill -0 "$SERVER_PID" 2>/dev/null; then
            kill "$SERVER_PID" || true
        fi
        wait "$SERVER_PID" || true
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Start FrankenRedis
"$FR_BIN" --bind 127.0.0.1 --port "$PORT" --mode "$MODE" --save "" --appendonly no &
SERVER_PID=$!

# Never issue writes to an unrelated server that won the port race.
verify_child() {
    python3 -B "$SCRIPT_DIR/_live_pair.py" --benchmark-child ready 127.0.0.1 \
        "$PORT" "$SERVER_PID" "$FR_BIN"
}
verify_child >initial.sha256
echo "Candidate SHA-256 $(<initial.sha256)"
if [[ -n "${FR_SHA256:-}" && "$FR_SHA256" != "$(<initial.sha256)" ]]; then
    echo "Candidate SHA-256 mismatch" >&2
    exit 2
fi
client() {
    "$TIMEOUT" 10 "$REDIS_CLI" -h 127.0.0.1 -p "$PORT" --raw -e "$@"
}

check() {
    local desc="$1"
    local expected="$2"
    shift 2
    TOTAL=$((TOTAL + 1))
    local actual
    if actual=$(client "$@") && [[ "$actual" = "$expected" ]]; then
        PASS=$((PASS + 1))
        echo "  PASS: $desc"
    else
        FAIL=$((FAIL + 1))
        echo "  FAIL: $desc"
        echo "    expected: $expected"
        echo "    actual:   $actual"
    fi
}

check_contains() {
    local desc="$1"
    local needle="$2"
    shift 2
    TOTAL=$((TOTAL + 1))
    local actual
    if actual=$(client "$@") && [[ "$actual" = *"$needle"* ]]; then
        PASS=$((PASS + 1))
        echo "  PASS: $desc"
    else
        FAIL=$((FAIL + 1))
        echo "  FAIL: $desc (does not contain '$needle')"
        echo "    actual: $actual"
    fi
}

echo "redis-cli smoke test against FrankenRedis on port $PORT"
echo "---"

# Basic connectivity
check "PING" "PONG" PING
check "empty database" "0" DBSIZE

# String operations
check "SET foo bar" "OK" SET foo bar
check "GET foo" "bar" GET foo
check "DBSIZE after first write" "1" DBSIZE
check "EVAL with declared key" "bar" EVAL "return redis.call('GET',KEYS[1])" 1 foo
check "APPEND foo baz" "6" APPEND foo baz
check "GET foo after APPEND" "barbaz" GET foo

# Key operations
check "EXISTS foo" "1" EXISTS foo
check "DEL foo" "1" DEL foo
check "EXISTS foo after DEL" "0" EXISTS foo

# Numeric operations
check "SET counter 0" "OK" SET counter 0
check "INCR counter" "1" INCR counter
check "INCRBY counter 9" "10" INCRBY counter 9

# List operations
check "RPUSH mylist a" "1" RPUSH mylist a
check "RPUSH mylist b" "2" RPUSH mylist b
check "LLEN mylist" "2" LLEN mylist
check "LPOP mylist" "a" LPOP mylist

# Hash operations
check "HSET myhash field val" "1" HSET myhash field val
check "HGET myhash field" "val" HGET myhash field

# Set operations
check "SADD myset member1" "1" SADD myset member1
check "SISMEMBER myset member1" "1" SISMEMBER myset member1
check "SCARD myset" "1" SCARD myset

# Server info
check_contains "INFO server has redis_version" "redis_version:7.2.4" INFO server

# DBSIZE
check "DBSIZE" "4" DBSIZE

# Lua EVAL
check "EVAL return 42" "42" EVAL "return 42" 0
check "EVAL redis.call" "10" EVAL "return redis.call('GET','counter')" 0

# CONFIG
check "CONFIG GET maxmemory" $'maxmemory\n0' CONFIG GET maxmemory

# These commands must share one client connection.
check "transaction" $'OK\nQUEUED\nQUEUED\n11\n11' <<'COMMANDS'
MULTI
INCR counter
GET counter
EXEC
COMMANDS
check "committed value" "11" GET counter
check "RESP3 map" "field val" -3 HGETALL myhash

# A missing reply or server error must not look like a successful empty read.
rc=0
client INCR mylist >error.stdout 2>error.stderr || rc=$?
if [[ "$rc" != 1 || -s error.stdout ]] || ! grep -q '^WRONGTYPE ' error.stderr; then
    echo "Expected redis-cli -e to reject INCR on a list (exit=$rc)" >&2
    cat error.stderr >&2
    exit 1
fi
check "list unchanged after WRONGTYPE" "1" LLEN mylist

# --pipe expects RESP, not a series of interactive command lines.
printf "*3\r\n\$3\r\nSET\r\n\$4\r\nblob\r\n\$5\r\na\x00\r\nb\r\n*2\r\n\$3\r\nGET\r\n\$4\r\nblob\r\n" >commands.resp
check "pipe consumed two requests" \
    $'All data transferred. Waiting for the last reply...\nLast reply received from server.\nerrors: 0, replies: 2' \
    --pipe --pipe-timeout 4 <commands.resp
printf 'a\x00\r\nb' >expected.bin
client -D '' GET blob >observed.bin
cmp expected.bin observed.bin
verify_child >final.sha256
cmp initial.sha256 final.sha256

echo "---"
echo "Results: $PASS/$TOTAL passed, $FAIL failed"

if [ "$FAIL" -gt 0 ]; then
    exit 1
fi
