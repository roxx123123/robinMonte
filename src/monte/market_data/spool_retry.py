"""Preserve missing-segment events separately and retry them on each ingest run."""

from datetime import datetime
from monte.project_time import PROJECT_TIMEZONE
import json
from pathlib import Path


def spool_event_paths(spool_root: Path) -> tuple[Path, ...]:
    return tuple(sorted(spool_root.glob("*.json"))) + tuple(
        sorted((spool_root / "retry").glob("*.json"))
    )


def preserve_missing_event(
    spool_root: Path, event_path: Path, segment_path: Path, error: FileNotFoundError
) -> dict[str, str]:
    retry_root = spool_root / "retry"
    retry_root.mkdir(parents=True, exist_ok=True)
    target = retry_root / event_path.name
    if event_path != target:
        # Never overwrite another event with a colliding name.
        if target.exists():
            raise FileExistsError(f"retry event already exists: {target}")
        event_path.rename(target)
    record = {
        "event_path": str(target),
        "local_path": str(segment_path),
        "error": str(error),
        "last_checked_at": datetime.now(PROJECT_TIMEZONE).isoformat(),
    }
    error_root = retry_root / "errors"
    error_root.mkdir(exist_ok=True)
    report = error_root / target.name
    temporary = report.with_suffix(".tmp")
    temporary.write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
    temporary.replace(report)
    return record


def acknowledge_event(spool_root: Path, event_path: Path) -> None:
    event_path.unlink()
    if event_path.parent == spool_root / "retry":
        (spool_root / "retry" / "errors" / event_path.name).unlink(missing_ok=True)
