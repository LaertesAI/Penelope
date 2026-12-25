#!/usr/bin/env python3
"""Writes core/src/model-windows.txt: the context window of every chat model of the providers Penelope knows.
Source: https://models.dev/api.json (MIT). `python3 scripts/model-windows.py [api.json]` reads a saved copy."""
import json, sys, urllib.request
from pathlib import Path

PROVIDERS = """anthropic openai google xai deepseek mistral moonshotai zai zhipuai alibaba alibaba-cn alibaba-token-plan alibaba-coding-plan
opencode-go opencode groq cerebras cohere togetherai fireworks-ai perplexity deepinfra nebius novita-ai huggingface github-models openrouter""".split()
if len(sys.argv) > 1:
    data = json.loads(Path(sys.argv[1]).read_text())
else:
    ask = urllib.request.Request("https://models.dev/api.json", headers={"User-Agent": "model-windows"})
    data = json.load(urllib.request.urlopen(ask, timeout=60))
found = {}
for provider in PROVIDERS:
    for name, model in data.get(provider, {}).get("models", {}).items():
        window = (model.get("limit") or {}).get("context") or 0
        if window >= 1024 and "text" in (model.get("modalities") or {}).get("output", ["text"]):
            # The maker of a model stands first in the list and wins over the hosts.
            found.setdefault(name.lower().rsplit("/", 1)[-1].split(":")[0], window)
out = Path(__file__).resolve().parent.parent / "core/src/model-windows.txt"
out.write_text("".join(f"{name} {window}\n" for name, window in sorted(found.items())))
print(len(found), "models,", out.stat().st_size, "bytes")
