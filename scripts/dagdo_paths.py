"""Where DAG-do keeps its data, resolved the same way the app does.

`--file` / `--data-dir` beat `DAGDO_DATA_DIR`, which beats `$XDG_DATA_HOME`,
which falls back to `~/.local/share`. Only the environment half is reproduced
here — scripts in this skill never pass the flags.
"""

import os
from pathlib import Path

FILE_NAME = "graph.json"


def data_dir() -> Path:
    explicit = os.environ.get("DAGDO_DATA_DIR")
    if explicit:
        return Path(explicit)
    base = os.environ.get("XDG_DATA_HOME")
    # The XDG spec says a relative value must be ignored, and the app obeys it.
    if base and Path(base).is_absolute():
        return Path(base) / "dagdo"
    return Path.home() / ".local" / "share" / "dagdo"


def graph_path() -> Path:
    return data_dir() / FILE_NAME


def existing_titles() -> list[str]:
    """Titles already in the saved graph, in file order.

    Used to tell a typo'd `after` reference from one that will resolve against
    the live graph. Missing or unreadable file means "no help available", not a
    failure — the import may still be perfectly good.
    """
    import json

    try:
        document = json.loads(graph_path().read_text())
    except (OSError, ValueError):
        return []
    tasks = document.get("tasks")
    if not isinstance(tasks, list):
        return []
    return [t["title"] for t in tasks if isinstance(t, dict) and isinstance(t.get("title"), str)]
