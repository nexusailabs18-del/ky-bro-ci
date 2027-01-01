#!/usr/bin/env python3
"""Ask the VPS LiteLLM proxy (qwen4-35b-a3b-bro) a question; print the answer.

The proxy listens on 127.0.0.1:4000 on the VPS, so the request is made there over
SSH. The prompt travels base64-encoded to avoid shell quoting entirely.
"""
import base64
import os
import shlex
import subprocess
import sys

MODEL = os.environ.get("QWEN_MODEL", "qwen4-35b-a3b-bro")
MAX_TOKENS = int(os.environ.get("QWEN_MAX_TOKENS", "4000"))
HERE = os.path.dirname(os.path.abspath(__file__))

REMOTE = '''
import base64, json, urllib.request
prompt = base64.b64decode("{b64}").decode()
key = open("/home/ubuntu/.config/opencode/litellm-key").read().strip()
body = json.dumps({{
    "model": "{model}",
    "messages": [{{"role": "user", "content": prompt}}],
    "max_tokens": {max_tokens},
    "temperature": 0.2,
}}).encode()
req = urllib.request.Request(
    "http://127.0.0.1:4000/v1/chat/completions",
    data=body,
    headers={{"Authorization": "Bearer " + key, "Content-Type": "application/json"}},
)
with urllib.request.urlopen(req, timeout=600) as r:
    d = json.load(r)
print(d["choices"][0]["message"]["content"])
'''


def ask(prompt):
    b64 = base64.b64encode(prompt.encode()).decode()
    script = REMOTE.format(b64=b64, model=MODEL, max_tokens=MAX_TOKENS)
    proc = subprocess.run(
        [os.path.join(HERE, "vps.sh"), "python3 -c " + shlex.quote(script)],
        capture_output=True, text=True,
        env=dict(os.environ, VPS_TIMEOUT="620"),
    )
    if proc.returncode != 0:
        raise RuntimeError(f"qwen call failed rc={proc.returncode}: {proc.stderr[:400]}")
    return proc.stdout


if __name__ == "__main__":
    sys.stdout.write(ask(sys.stdin.read()))
