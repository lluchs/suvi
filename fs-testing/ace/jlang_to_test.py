#!/usr/bin/env python3

import os
import pathlib
import re
import yaml

SRC_DIR = pathlib.Path("j-lang-files")
CHECKPOINT_RE = re.compile(r"checkpoint\s+(\d+)")

for src_path in SRC_DIR.iterdir():
    if not src_path.is_file():
        continue

    jlang = src_path.read_text(encoding="utf-8")
    jlang_encoded = jlang.replace("\\", "\\\\").replace("\n", "\\n").replace("'", "'\\''").replace("%", "%%")
    checkpoints = [int(m.group(1)) for m in CHECKPOINT_RE.finditer(jlang)]
    data = {
        "trace_cmd_suffix": f"printf '{jlang_encoded}' | (cd /mnt && jlang)",
        "checkpoint_range": [max(checkpoints) - 1, max(checkpoints)],
        "dump_cmd_suffix": "true",
    }

    dst_path = pathlib.Path(f"test_{src_path.name}.yaml")
    dst_path.write_text(yaml.safe_dump(data), encoding="utf-8")
