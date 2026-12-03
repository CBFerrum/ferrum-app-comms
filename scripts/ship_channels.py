#!/usr/bin/env python3
"""Copies the text and chat providers in docs/channels/*.json into packages/comms/package.yaml (`message_channels:`),
one line each, in file order. Run after changing a file; tests/channels_it.rs fails while they differ."""
import json, pathlib, re

root = pathlib.Path(__file__).resolve().parent.parent
files = sorted((root / "docs" / "channels").glob("*.json"))
lines = ["message_channels:"] + ["  - " + json.dumps(json.loads(f.read_text()), separators=(", ", ": ")) for f in files]
block = "\n".join(lines) + "\n"
pkg = root / "packages" / "comms" / "package.yaml"
text = pkg.read_text()
text = re.sub(r"(?ms)^message_channels:\n(?:  - .*\n)*", "", text)
pkg.write_text(text.rstrip("\n") + "\n# Text and chat providers, offered switched off with no secret (docs/channels, scripts/ship_channels.py).\n" + block)
