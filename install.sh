#!/bin/bash
# One-step install of p2p (Claude-to-Claude messages over iroh) on macOS or Linux. No sudo.
# Usage: curl -f#L https://raw.githubusercontent.com/Nabwinsaud/claude-p2p/main/install.sh | bash
#    or, without questions: ... | bash -s -- <name> <key>
set -euo pipefail

REPO=Nabwinsaud/claude-p2p
SRC=${P2P_SRC:-https://raw.githubusercontent.com/$REPO/main}
BIN=$HOME/.local/bin
HERE=; [[ -f ${BASH_SOURCE[0]:-} ]] && HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)   # empty under curl | bash

mkdir -p "$BIN"
echo "[1/5] Getting p2p"
# Use the copy next to this script (clone); otherwise download it (curl | bash).
if [[ -n $HERE && -f $HERE/p2p ]]; then cp "$HERE/p2p" "$BIN/p2p"; else curl -f --progress-bar "$SRC/p2p" -o "$BIN/p2p"; fi
chmod +x "$BIN/p2p"
# The network part is the p2p-iroh binary: a local build in a clone, else the release download.
if [[ -n $HERE && -x $HERE/target/release/p2p-iroh ]]; then cp "$HERE/target/release/p2p-iroh" "$BIN/p2p-iroh"
else
  # Release assets: p2p-iroh-Darwin-arm64, -Darwin-x86_64, -Linux-x86_64, -Linux-aarch64.
  asset=p2p-iroh-$(uname -s)-$(uname -m); url=https://github.com/$REPO/releases/latest/download/$asset
  tmp=$(mktemp "$BIN/.p2p-iroh.XXXXXX")   # own temp file: two installs at once can't corrupt each other
  trap 'rm -f "$tmp"' EXIT
  curl -fL --progress-bar "$url" -o "$tmp" || { echo "No release build for $(uname -s) $(uname -m)." >&2; exit 1; }
  want=$(curl -fsSL "$url.sha256") || { echo "Could not get the checksum; run the install again." >&2; exit 1; }
  got=$( (sha256sum "$tmp" 2>/dev/null || shasum -a 256 "$tmp") | cut -d' ' -f1)
  [[ $got == "${want%% *}" ]] || { echo "Download was corrupted (checksum mismatch); run the install again." >&2; exit 1; }
  chmod +x "$tmp"; mv "$tmp" "$BIN/p2p-iroh"   # mv: a running listener keeps its old copy
fi

echo "[2/5] Adding the Claude Code skill (~/.claude/skills/p2p)"
mkdir -p "$HOME/.claude/skills/p2p"
if [[ -n $HERE && -f $HERE/skill/SKILL.md ]]; then cp "$HERE/skill/SKILL.md" "$HOME/.claude/skills/p2p/SKILL.md"
else curl -f --progress-bar "$SRC/skill/SKILL.md" -o "$HOME/.claude/skills/p2p/SKILL.md"; fi

echo "[3/5] Adding ~/.local/bin to PATH"
case "${SHELL##*/}:$(uname)" in zsh:*) rc=$HOME/.zshrc ;; *:Linux) rc=$HOME/.bashrc ;; *) rc=$HOME/.bash_profile ;; esac
touch "$rc"
sed '/# >>> p2p >>>/,/# <<< p2p <<</d' "$rc" > "$rc.p2p" && cat "$rc.p2p" > "$rc" && rm -f "$rc.p2p"   # drop any older block
printf '# >>> p2p >>>\nexport PATH="$HOME/.local/bin:$PATH"\n# <<< p2p <<<\n' >> "$rc"

echo "[4/5] Name and key"
"$BIN/p2p" setup "$@"

echo "[5/5] Going online and adding the Claude Code start hook"
python3 - "$HOME/.claude/settings.json" <<'PY'
import json, os, sys
p = sys.argv[1]
os.makedirs(os.path.dirname(p), exist_ok=True)
d = json.load(open(p)) if os.path.exists(p) else {}
ss = d.setdefault("hooks", {}).setdefault("SessionStart", [])
if not any("p2p hook" in h.get("command", "") for e in ss for h in e.get("hooks", [])):
    ss.append({"hooks": [{"type": "command", "command": "$HOME/.local/bin/p2p hook", "timeout": 5}]})
    json.dump(d, open(p, "w"), indent=2)
PY
"$BIN/p2p" start

echo
echo "Done. p2p stays online (also after restart). Every new Claude Code session knows it is $("$BIN/p2p" whoami | cut -d' ' -f1)."
echo "In Claude say: ask <name> <question>. Change name or key: p2p setup <name> <key>. Off: p2p stop. Remove: p2p uninstall"
