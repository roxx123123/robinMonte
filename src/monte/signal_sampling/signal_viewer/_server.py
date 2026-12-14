from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
from monte.project_time import PROJECT_TIMEZONE
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import mmap
from pathlib import Path
import tempfile
import threading
from typing import BinaryIO
from urllib.parse import urlparse, urlsplit
import webbrowser

from ._html import _viewer_html
from ._simulation import _enrich_viewer_trace_signal_tree_from_strategy

_FRAME_SUMMARY_KEYS = (
    "index",
    "kind",
    "packet_index",
    "packet_update_index",
    "packet_update_count",
    "timestamp_ns",
    "timestamp",
)
_TRACE_INDEX_SCHEMA_VERSION = 1
_TRACE_INDEX_SUFFIX = ".signal-viewer-index.json"

@dataclass
class SignalViewerServer:
    temp_dir: tempfile.TemporaryDirectory[str]
    trace_path: Path
    host: str
    port: int
    title: str
    _httpd: ThreadingHTTPServer | None = None
    _thread: threading.Thread | None = None
    _trace_store: "_LazyTraceStore | None" = None

    @property
    def url(self) -> str:
        if self._httpd is None:
            return f"http://{self.host}:{self.port}/"
        host, port = self._httpd.server_address[:2]
        return f"http://{host}:{port}/"

    def start(self, *, background: bool = True) -> None:
        if self._httpd is not None:
            if background and self._thread is None:
                self._start_background_thread()
            return
        trace_store = _LazyTraceStore(self.trace_path)
        try:
            trace_store.warm()
            handler = _viewer_handler(self.trace_path, self.title, trace_store)
            self._httpd = ThreadingHTTPServer((self.host, self.port), handler)
            self._httpd.daemon_threads = True
        except Exception:
            trace_store.close()
            raise
        self._trace_store = trace_store
        if background:
            self._start_background_thread()

    def serve_forever(self) -> None:
        if self._httpd is None:
            self.start(background=False)
        assert self._httpd is not None
        self._httpd.serve_forever()

    def shutdown(self) -> None:
        if self._httpd is not None:
            if self._thread is not None:
                self._httpd.shutdown()
            self._httpd.server_close()
            self._httpd = None
        if self._thread is not None:
            self._thread.join(timeout=1)
            self._thread = None
        if self._trace_store is not None:
            self._trace_store.close()
            self._trace_store = None
        self.temp_dir.cleanup()

    def _start_background_thread(self) -> None:
        assert self._httpd is not None
        self._thread = threading.Thread(
            target=self._httpd.serve_forever,
            name="monte-signal-viewer",
            daemon=True,
        )
        self._thread.start()


def serve_signal_viewer_trace(
    trace_path: str | Path,
    *,
    title: str | None = None,
    host: str = "127.0.0.1",
    port: int = 0,
    open_browser: bool = True,
    block: bool = True,
) -> SignalViewerServer:
    """Serve an existing signal viewer trace without regenerating it."""

    path = Path(trace_path)
    if not path.is_file():
        raise FileNotFoundError(f"signal viewer trace does not exist: {path}")
    _enrich_viewer_trace_signal_tree_from_strategy(path)
    temp_dir = tempfile.TemporaryDirectory(prefix="monte-signal-viewer-serve-")
    server = SignalViewerServer(
        temp_dir=temp_dir,
        trace_path=path,
        host=host,
        port=port,
        title=title or f"Signal viewer: {path.name}",
    )
    try:
        server.start(background=not block)
    except Exception:
        temp_dir.cleanup()
        raise
    if open_browser:
        webbrowser.open(server.url)
    print(f"signal viewer: {server.url}", flush=True)
    if block:
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
        finally:
            server.shutdown()
    return server


def copy_signal_viewer_trace_index(
    source_trace_path: str | Path,
    destination_trace_path: str | Path,
) -> bool:
    source = Path(source_trace_path)
    destination = Path(destination_trace_path)
    destination_index = _trace_index_path(destination)
    cached = _load_trace_index(_trace_index_path(source), source.stat())
    if cached is None:
        _unlink_missing_ok(destination_index)
        return False
    manifest_bytes, packet_frame_ranges = cached
    _write_trace_index(
        destination_index,
        destination.stat(),
        manifest_bytes,
        packet_frame_ranges,
    )
    return destination_index.is_file()


def _viewer_timestamp(value: int | str | datetime) -> int | str:
    if isinstance(value, int):
        return value
    if isinstance(value, datetime):
        timestamp = value
        if timestamp.tzinfo is None:
            timestamp = timestamp.replace(tzinfo=PROJECT_TIMEZONE)
        return timestamp.astimezone(timezone.utc).isoformat().replace("+00:00", "Z")

    raw = str(value).strip()
    if "T" not in raw and " " in raw:
        head, tail = raw.split(" ", 1)
        raw = f"{head}T{tail}"
    if raw.endswith("Z"):
        raw = f"{raw[:-1]}+00:00"
    parsed = datetime.fromisoformat(raw)
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=PROJECT_TIMEZONE)
    return parsed.astimezone(timezone.utc).isoformat().replace("+00:00", "Z")


_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})
_WILDCARD_HOSTS = frozenset({"", "0.0.0.0", "::"})


def _parse_host_header(raw_host: str) -> tuple[str, int | None] | None:
    host = raw_host.strip()
    if not host:
        return None
    if any(ch.isspace() or ch in "/?#@\\" for ch in host):
        return None
    if host.startswith("["):
        end_bracket = host.find("]")
        if end_bracket <= 1:
            return None
        hostname = host[1:end_bracket].lower()
        rest = host[end_bracket + 1 :]
        if not rest:
            return hostname, None
        if not rest.startswith(":"):
            return None
        port_str = rest[1:]
    elif ":" in host:
        if host.count(":") > 1:
            return None
        hostname, port_str = host.split(":", 1)
        hostname = hostname.lower()
    else:
        return host.lower(), None

    if not hostname or not port_str.isascii() or not port_str.isdigit():
        return None
    port = int(port_str)
    if port < 1 or port > 65535:
        return None
    return hostname, port


def _allowed_hosts(bound_host: str) -> frozenset[str]:
    normalized = bound_host.strip().lower()
    if normalized.startswith("[") and normalized.endswith("]"):
        normalized = normalized[1:-1]
    if normalized in _WILDCARD_HOSTS:
        return _LOOPBACK_HOSTS
    return _LOOPBACK_HOSTS | {normalized}


def _origin_matches_host(
    raw_origin: str,
    request_host: tuple[str, int | None],
) -> bool:
    origin = raw_origin.strip()
    if not origin:
        return False
    parsed = urlsplit(origin)
    if parsed.scheme not in {"http", "https"}:
        return False
    if parsed.path or parsed.query or parsed.fragment:
        return False
    if parsed.username is not None or parsed.password is not None:
        return False
    parsed_origin_host = _parse_host_header(parsed.netloc)
    if parsed_origin_host is None:
        return False
    default_port = 443 if parsed.scheme == "https" else 80
    origin_hostname, origin_port = parsed_origin_host
    req_hostname, req_port = request_host
    return (
        origin_hostname == req_hostname
        and (origin_port or default_port) == (req_port or 80)
    )


def _viewer_handler(
    trace_path: Path,
    title: str,
    trace_store: "_LazyTraceStore",
) -> type[BaseHTTPRequestHandler]:
    page = _viewer_html(title)

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            bound_host = str(self.server.server_address[0])
            host_headers = self.headers.get_all("Host") or []
            parsed_host = (
                _parse_host_header(host_headers[0]) if len(host_headers) == 1 else None
            )
            if parsed_host is None or parsed_host[0] not in _allowed_hosts(bound_host):
                self._send(421, "text/plain; charset=utf-8", b"misdirected request\n")
                return

            origin_headers = self.headers.get_all("Origin") or []
            if len(origin_headers) > 1 or (
                len(origin_headers) == 1
                and not _origin_matches_host(origin_headers[0], parsed_host)
            ):
                self._send(403, "text/plain; charset=utf-8", b"forbidden origin\n")
                return

            route = urlparse(self.path).path
            if route in {"", "/"}:
                self._send(200, "text/html; charset=utf-8", page.encode("utf-8"))
                return
            if route == "/trace.json":
                self._send(
                    200,
                    "application/json; charset=utf-8",
                    trace_path.read_bytes(),
                )
                return
            if route == "/trace-manifest.json":
                try:
                    body = trace_store.manifest_bytes()
                except Exception as exc:  # pragma: no cover - defensive HTTP path
                    self._send(
                        500,
                        "text/plain; charset=utf-8",
                        f"failed to build trace manifest: {exc}\n".encode("utf-8"),
                    )
                    return
                self._send(200, "application/json; charset=utf-8", body)
                return
            packet_ordinal = _packet_route_ordinal(route)
            if packet_ordinal is not None:
                try:
                    body = trace_store.packet_bytes(packet_ordinal)
                except Exception as exc:  # pragma: no cover - defensive HTTP path
                    self._send(
                        500,
                        "text/plain; charset=utf-8",
                        f"failed to load packet {packet_ordinal}: {exc}\n".encode(
                            "utf-8"
                        ),
                    )
                    return
                if body is None:
                    self._send(404, "text/plain; charset=utf-8", b"not found\n")
                    return
                self._send(200, "application/json; charset=utf-8", body)
                return
            self._send(404, "text/plain; charset=utf-8", b"not found\n")

        def log_message(self, format: str, *args: object) -> None:
            return

        def _send(self, status: int, content_type: str, body: bytes) -> None:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("X-Frame-Options", "DENY")
            self.send_header("Content-Security-Policy", "frame-ancestors 'none'")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    return Handler


def _packet_route_ordinal(route: str) -> int | None:
    prefix = "/packets/"
    suffix = ".json"
    if not route.startswith(prefix) or not route.endswith(suffix):
        return None
    raw = route[len(prefix) : -len(suffix)]
    if not raw:
        return None
    try:
        ordinal = int(raw)
    except ValueError:
        return None
    return ordinal if ordinal >= 0 else None


class _LazyTraceStore:
    def __init__(self, trace_path: Path) -> None:
        self._trace_path = trace_path
        self._lock = threading.Lock()
        self._index: _IndexedTrace | None = None

    def manifest_bytes(self) -> bytes:
        return self._ensure_index().manifest_bytes

    def warm(self) -> None:
        self._ensure_index()

    def packet_bytes(self, packet_ordinal: int) -> bytes | None:
        indexed = self._ensure_index()
        if packet_ordinal < 0 or packet_ordinal >= len(indexed.packet_frame_ranges):
            return None
        ranges = indexed.packet_frame_ranges[packet_ordinal]
        body = bytearray()
        body.extend(b'{"packet":')
        body.extend(str(packet_ordinal).encode("ascii"))
        body.extend(b',"frames":[')
        for item_index, (start, end) in enumerate(ranges):
            if item_index:
                body.extend(b",")
            body.extend(indexed.trace_mmap[start:end])
        body.extend(b"]}")
        return bytes(body)

    def close(self) -> None:
        with self._lock:
            if self._index is not None:
                self._index.close()
                self._index = None

    def _ensure_index(self) -> "_IndexedTrace":
        with self._lock:
            if self._index is None:
                self._index = _IndexedTrace.from_trace(self._trace_path)
            return self._index


@dataclass
class _IndexedTrace:
    trace_file: BinaryIO
    trace_mmap: mmap.mmap
    manifest_bytes: bytes
    packet_frame_ranges: list[list[tuple[int, int]]]

    @classmethod
    def from_trace(cls, trace_path: Path) -> "_IndexedTrace":
        trace_file = trace_path.open("rb")
        try:
            trace_stat = trace_path.stat()
            trace_mmap = mmap.mmap(trace_file.fileno(), 0, access=mmap.ACCESS_READ)
        except Exception:
            trace_file.close()
            raise
        try:
            index_path = _trace_index_path(trace_path)
            cached = _load_trace_index(index_path, trace_stat)
            if cached is None:
                frames_start, frames_end = _find_top_level_frames_array(trace_mmap)
                metadata = _trace_metadata_without_frames(
                    trace_mmap,
                    frames_start,
                    frames_end,
                )
                summary_signal_ids = _summary_signal_ids(metadata)
                summaries, packet_frame_ranges = _index_trace_frames(
                    trace_mmap,
                    frames_start,
                    frames_end,
                    summary_signal_ids,
                )
                metadata["frames"] = summaries
                metadata["lazy_frames"] = True
                metadata["frame_count"] = len(summaries)
                metadata["packet_count"] = len(packet_frame_ranges)
                manifest_bytes = json.dumps(
                    metadata,
                    separators=(",", ":"),
                ).encode("utf-8")
                _write_trace_index(
                    index_path,
                    trace_stat,
                    manifest_bytes,
                    packet_frame_ranges,
                )
            else:
                manifest_bytes, packet_frame_ranges = cached
        except Exception:
            trace_mmap.close()
            trace_file.close()
            raise
        return cls(
            trace_file=trace_file,
            trace_mmap=trace_mmap,
            manifest_bytes=manifest_bytes,
            packet_frame_ranges=packet_frame_ranges,
        )

    def close(self) -> None:
        self.trace_mmap.close()
        self.trace_file.close()


def _trace_index_path(trace_path: Path) -> Path:
    return trace_path.with_name(f"{trace_path.name}{_TRACE_INDEX_SUFFIX}")


def _unlink_missing_ok(path: Path) -> None:
    try:
        path.unlink()
    except FileNotFoundError:
        pass
    except OSError:
        return


def _load_trace_index(
    index_path: Path,
    trace_stat: object,
) -> tuple[bytes, list[list[tuple[int, int]]]] | None:
    try:
        payload = json.loads(index_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(payload, dict):
        return None
    if payload.get("schema_version") != _TRACE_INDEX_SCHEMA_VERSION:
        return None
    trace = payload.get("trace")
    if not isinstance(trace, dict):
        return None
    if trace.get("size") != trace_stat.st_size:
        return None
    if trace.get("mtime_ns") != trace_stat.st_mtime_ns:
        return None
    manifest = payload.get("manifest")
    if not isinstance(manifest, dict):
        return None
    packet_frame_ranges = _packet_frame_ranges_from_json(
        payload.get("packet_frame_ranges")
    )
    if packet_frame_ranges is None:
        return None
    return (
        json.dumps(manifest, separators=(",", ":")).encode("utf-8"),
        packet_frame_ranges,
    )


def _write_trace_index(
    index_path: Path,
    trace_stat: object,
    manifest_bytes: bytes,
    packet_frame_ranges: list[list[tuple[int, int]]],
) -> None:
    try:
        manifest = json.loads(manifest_bytes)
        payload = {
            "schema_version": _TRACE_INDEX_SCHEMA_VERSION,
            "trace": {
                "size": trace_stat.st_size,
                "mtime_ns": trace_stat.st_mtime_ns,
            },
            "manifest": manifest,
            "packet_frame_ranges": packet_frame_ranges,
        }
        temp_path = index_path.with_name(f".{index_path.name}.tmp")
        temp_path.write_text(
            json.dumps(payload, separators=(",", ":")),
            encoding="utf-8",
        )
        temp_path.replace(index_path)
    except (OSError, json.JSONDecodeError):
        return


def _packet_frame_ranges_from_json(
    value: object,
) -> list[list[tuple[int, int]]] | None:
    if not isinstance(value, list):
        return None
    packet_frame_ranges: list[list[tuple[int, int]]] = []
    for packet_ranges in value:
        if not isinstance(packet_ranges, list):
            return None
        ranges: list[tuple[int, int]] = []
        for item in packet_ranges:
            if not isinstance(item, list | tuple) or len(item) != 2:
                return None
            start, end = item
            if not isinstance(start, int) or not isinstance(end, int):
                return None
            if start < 0 or end < start:
                return None
            ranges.append((start, end))
        packet_frame_ranges.append(ranges)
    return packet_frame_ranges


def _trace_metadata_without_frames(
    trace_mmap: mmap.mmap,
    frames_start: int,
    frames_end: int,
) -> dict[str, object]:
    metadata_bytes = trace_mmap[: frames_start + 1] + trace_mmap[frames_end - 1 :]
    metadata = json.loads(metadata_bytes)
    if not isinstance(metadata, dict):
        raise ValueError("trace root must be a JSON object")
    metadata["frames"] = []
    return metadata


def _index_trace_frames(
    trace_mmap: mmap.mmap,
    frames_start: int,
    frames_end: int,
    summary_signal_ids: list[str],
) -> tuple[list[dict[str, object]], list[list[tuple[int, int]]]]:
    summaries: list[dict[str, object]] = []
    packet_ordinals: dict[object, int] = {}
    packet_frame_ranges: list[list[tuple[int, int]]] = []
    pos = _skip_json_ws(trace_mmap, frames_start + 1, frames_end)
    while pos < frames_end - 1:
        if trace_mmap[pos] == ord("]"):
            break
        if trace_mmap[pos] != ord("{"):
            raise ValueError(f"expected trace frame object at byte {pos}")
        frame_start = pos
        frame_end = _scan_json_value_end(trace_mmap, frame_start, frames_end)
        frame = json.loads(trace_mmap[frame_start:frame_end])
        if not isinstance(frame, dict):
            raise ValueError(f"trace frame at byte {frame_start} is not an object")
        summaries.append(_frame_summary(frame, summary_signal_ids))
        packet_key = frame.get("packet_index")
        if packet_key not in packet_ordinals:
            packet_ordinals[packet_key] = len(packet_frame_ranges)
            packet_frame_ranges.append([])
        packet_frame_ranges[packet_ordinals[packet_key]].append((frame_start, frame_end))
        pos = _skip_json_ws(trace_mmap, frame_end, frames_end)
        if pos < frames_end and trace_mmap[pos] == ord(","):
            pos = _skip_json_ws(trace_mmap, pos + 1, frames_end)
    return summaries, packet_frame_ranges


def _summary_signal_ids(metadata: dict[str, object]) -> list[str]:
    top_level = metadata.get("top_level_signals")
    if isinstance(top_level, list):
        ids = [
            item.get("id")
            for item in top_level
            if isinstance(item, dict) and isinstance(item.get("id"), str)
        ]
        if ids:
            return ids
    signals = metadata.get("signals")
    if isinstance(signals, list):
        for item in signals:
            if isinstance(item, dict) and isinstance(item.get("id"), str):
                return [item["id"]]
    return []


def _frame_summary(
    frame: dict[str, object],
    summary_signal_ids: list[str],
) -> dict[str, object]:
    summary = {key: frame[key] for key in _FRAME_SUMMARY_KEYS if key in frame}
    if frame.get("kind") == "end_of_packet":
        book = frame.get("book")
        if isinstance(book, dict):
            summary["book"] = _book_summary(book)
        books = frame.get("books")
        if isinstance(books, list):
            summary["books"] = [
                _book_summary(item) for item in books if isinstance(item, dict)
            ]
        signals = frame.get("signals")
        if isinstance(signals, dict):
            summary["signals"] = {
                signal_id: signals[signal_id]
                for signal_id in summary_signal_ids
                if signal_id in signals
            }
    return summary


def _book_summary(book: dict[str, object]) -> dict[str, object]:
    summary: dict[str, object] = {}
    if "instrument" in book:
        summary["instrument"] = book["instrument"]
    best_bid = _best_book_level(book, "best_bid", "bids")
    best_ask = _best_book_level(book, "best_ask", "asks")
    if best_bid is not None:
        summary["best_bid"] = best_bid
        summary["bids"] = [best_bid]
    else:
        summary["bids"] = []
    if best_ask is not None:
        summary["best_ask"] = best_ask
        summary["asks"] = [best_ask]
    else:
        summary["asks"] = []
    return summary


def _best_book_level(
    book: dict[str, object],
    best_key: str,
    levels_key: str,
) -> object | None:
    best = book.get(best_key)
    if best is not None:
        return best
    levels = book.get(levels_key)
    if isinstance(levels, list) and levels:
        return levels[0]
    return None


def _find_top_level_frames_array(trace_mmap: mmap.mmap) -> tuple[int, int]:
    end = len(trace_mmap)
    pos = _skip_json_ws(trace_mmap, 0, end)
    if pos >= end or trace_mmap[pos] != ord("{"):
        raise ValueError("trace root must be a JSON object")
    pos = _skip_json_ws(trace_mmap, pos + 1, end)
    while pos < end:
        if trace_mmap[pos] == ord("}"):
            break
        if trace_mmap[pos] != ord('"'):
            raise ValueError(f"expected top-level key at byte {pos}")
        key_start = pos
        key_end = _scan_json_string_end(trace_mmap, key_start, end)
        key = json.loads(trace_mmap[key_start:key_end])
        pos = _skip_json_ws(trace_mmap, key_end, end)
        if pos >= end or trace_mmap[pos] != ord(":"):
            raise ValueError(f"expected ':' after top-level key at byte {key_end}")
        value_start = _skip_json_ws(trace_mmap, pos + 1, end)
        value_end = _scan_json_value_end(trace_mmap, value_start, end)
        if key == "frames":
            if trace_mmap[value_start] != ord("["):
                raise ValueError("trace frames field must be an array")
            return value_start, value_end
        pos = _skip_json_ws(trace_mmap, value_end, end)
        if pos < end and trace_mmap[pos] == ord(","):
            pos = _skip_json_ws(trace_mmap, pos + 1, end)
    raise ValueError("trace JSON does not contain a top-level frames array")


def _skip_json_ws(trace_mmap: mmap.mmap, pos: int, end: int) -> int:
    while pos < end and trace_mmap[pos] in b" \t\r\n":
        pos += 1
    return pos


def _scan_json_string_end(trace_mmap: mmap.mmap, pos: int, end: int) -> int:
    if pos >= end or trace_mmap[pos] != ord('"'):
        raise ValueError(f"expected JSON string at byte {pos}")
    pos += 1
    escaped = False
    while pos < end:
        char = trace_mmap[pos]
        if escaped:
            escaped = False
        elif char == ord("\\"):
            escaped = True
        elif char == ord('"'):
            return pos + 1
        pos += 1
    raise ValueError("unterminated JSON string")


def _scan_json_value_end(trace_mmap: mmap.mmap, pos: int, end: int) -> int:
    pos = _skip_json_ws(trace_mmap, pos, end)
    if pos >= end:
        raise ValueError("unexpected end of JSON")
    first = trace_mmap[pos]
    if first == ord('"'):
        return _scan_json_string_end(trace_mmap, pos, end)
    if first not in (ord("{"), ord("[")):
        while pos < end and trace_mmap[pos] not in b",]} \t\r\n":
            pos += 1
        return pos

    stack = [first]
    pos += 1
    in_string = False
    escaped = False
    while pos < end:
        char = trace_mmap[pos]
        if in_string:
            if escaped:
                escaped = False
            elif char == ord("\\"):
                escaped = True
            elif char == ord('"'):
                in_string = False
            pos += 1
            continue

        if char == ord('"'):
            in_string = True
        elif char in (ord("{"), ord("[")):
            stack.append(char)
        elif char in (ord("}"), ord("]")):
            if not stack:
                raise ValueError(f"unexpected closing JSON delimiter at byte {pos}")
            opener = stack.pop()
            if (
                opener == ord("{")
                and char != ord("}")
                or opener == ord("[")
                and char != ord("]")
            ):
                raise ValueError(f"mismatched JSON delimiter at byte {pos}")
            if not stack:
                return pos + 1
        pos += 1
    raise ValueError("unterminated JSON value")
