#!/bin/bash
# Sequential benchmark pipeline on the FINAL binary (commit 665c20b).
# Replaces the per-stage log-watchers from the previous session: one driver,
# strict ordering, no concurrent benchmark instances (each stage also holds
# its own flock).
set -u
export PATH="$HOME/.cargo/bin:$PATH"
NITRO=/Users/aakritigarodia/Desktop/Projects/opensource-endeavours/nitro
FLEET=/tmp/nitro-fleet

echo "=== pipeline start $(date) binary=$(shasum -a 256 $NITRO/target/release/nitrod | cut -c1-12) ==="

echo "=== stage 1: python fleet ==="
python3 /tmp/nitro-fleetbench.py > /tmp/nitro-fleet.log 2>&1
echo "fleet exit=$? $(date)"

echo "=== stage 2: agent loops ==="
python3 /tmp/nitro-agentloop.py $FLEET/boltons $FLEET/.venvs/boltons/bin 'boltons/**/*.py' /tmp/nitro-agentloop-boltons.jsonl > /tmp/nitro-agentloop-boltons.log 2>&1
echo "loop boltons exit=$?"
python3 /tmp/nitro-agentloop.py $FLEET/click $FLEET/.venvs/click/bin 'src/**/*.py' /tmp/nitro-agentloop-click.jsonl > /tmp/nitro-agentloop-click.log 2>&1
echo "loop click exit=$?"
python3 /tmp/nitro-agentloop.py $FLEET/jinja $FLEET/.venvs/jinja/bin 'src/**/*.py' /tmp/nitro-agentloop-jinja.jsonl > /tmp/nitro-agentloop-jinja.log 2>&1
echo "loop jinja exit=$?"

echo "=== stage 3: typescript bench + agent loop ==="
python3 /tmp/nitro-tsbench.py > /tmp/nitro-tsbench-run.log 2>&1
echo "tsbench exit=$?"
python3 /tmp/nitro-ts-agentloop.py /tmp/nitro-ts-corpus/es-toolkit /tmp/nitro-ts-agentloop-es-toolkit.jsonl > /tmp/nitro-ts-agentloop-es-toolkit.log 2>&1
echo "ts agentloop es-toolkit exit=$?"
python3 /tmp/nitro-ts-agentloop.py /tmp/nitro-ts-corpus/ky /tmp/nitro-ts-agentloop-ky.jsonl > /tmp/nitro-ts-agentloop-ky.log 2>&1
echo "ts agentloop ky exit=$?"

echo "=== PIPELINE COMPLETE $(date) ==="
