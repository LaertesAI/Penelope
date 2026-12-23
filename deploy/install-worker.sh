#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

if ! command -v docker >/dev/null 2>&1; then
  echo "Docker fehlt. Installiere Docker: curl -fsSL https://get.docker.com | sh"
  exit 1
fi

if [ -z "${LAERTES_AGENT_TOKEN:-}" ]; then
  echo "Bitte LAERTES_AGENT_TOKEN setzen (aus der Laertes Control Plane):"
  echo "  LAERTES_AGENT_TOKEN=lai_... LAERTES_CONTROL_URL=https://62-83-75-122.sslip.io ./install-worker.sh"
  exit 2
fi

docker compose -f docker-compose.worker.yml up -d --build
echo "Penelope Worker läuft (Xvfb Virtual Desktop + Cloud Agent + Apps Server)."
