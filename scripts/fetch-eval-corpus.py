#!/usr/bin/env python3
"""Fetch & verify the pinned Mimir evaluation corpus (`SPEC-12`, `REQ-EVL-01`, `AC-050`).

Downloads the compact (<= 30 MB), 100% SHA-256-pinned public WAV corpus declared in
`eval/corpus_manifest.toml` exclusively from WOPR-egress-compatible GitHub origins
into `/tmp/mimir-eval-corpus`, then synthesizes the deterministic derived assets
(far-field -22 dB speaker bleed, 10 dB SNR noisy speech, synthetic room tone) with
pure-stdlib DSP. Finally writes `_corpus_index.json` recording the SHA-256 digest of
every file (downloads + derived) so `mimir-eval` can verify corpus integrity on
every run.

Idempotent: files already present with a matching digest are never re-downloaded.
Exits non-zero on any integrity, budget, or origin-policy violation.
"""

from __future__ import annotations

import array
import hashlib
import json
import math
import os
import shutil
import sys
import tempfile
import urllib.parse
import urllib.request
import wave

DEFAULT_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_OUT = "/tmp/mimir-eval-corpus"

# Only WOPR-egress-compatible GitHub origins (REQ-EVL-01).
ALLOWED_HOSTS = (
    "github.com",
    "raw.githubusercontent.com",
    "objects.githubusercontent.com",
    "codeload.github.com",
    "media.githubusercontent.com",
)

CHUNK = 1 << 16


def die(msg: str) -> "None":
    print(f"fetch-eval-corpus: ERROR: {msg}", file=sys.stderr)
    sys.exit(1)


def load_manifest(path: str) -> dict:
    try:
        import tomllib
    except ModuleNotFoundError as exc:  # pragma: no cover
        die(f"python3 tomllib unavailable (need Python >= 3.11): {exc}")
    with open(path, "rb") as fh:
        return tomllib.load(fh)


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        while True:
            block = fh.read(CHUNK)
            if not block:
                break
            h.update(block)
    return h.hexdigest()


def check_origin(url: str) -> None:
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme != "https":
        die(f"non-https corpus URL: {url}")
    host = parsed.hostname or ""
    if host not in ALLOWED_HOSTS:
        die(f"corpus URL host '{host}' is not a GitHub origin (REQ-EVL-01): {url}")


def download(url: str, dest: str, expected_sha256: str, expected_bytes: int) -> None:
    check_origin(url)
    if os.path.isfile(dest) and sha256_file(dest) == expected_sha256:
        print(f"  [ok] {dest} (cached, sha256 verified)")
        return
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    tmp = tempfile.NamedTemporaryFile(
        dir=os.path.dirname(dest), prefix=".part-", delete=False
    )
    try:
        h = hashlib.sha256()
        total = 0
        req = urllib.request.Request(url, headers={"User-Agent": "mimir-eval-corpus/1.0"})
        with urllib.request.urlopen(req, timeout=120) as resp, open(tmp.name, "wb") as out:
            shutil.copyfileobj(resp, out, CHUNK)
            out.flush()
            os.fsync(out.fileno())
        with open(tmp.name, "rb") as fh:
            while True:
                block = fh.read(CHUNK)
                if not block:
                    break
                h.update(block)
                total += len(block)
        digest = h.hexdigest()
        if digest != expected_sha256:
            die(f"{url}: sha256 mismatch (got {digest}, want {expected_sha256})")
        if total != expected_bytes:
            die(f"{url}: size mismatch (got {total}, want {expected_bytes})")
        os.replace(tmp.name, dest)
        print(f"  [dl] {dest} ({total} bytes, sha256 verified)")
    finally:
        if os.path.exists(tmp.name):
            os.unlink(tmp.name)


# --------------------------------------------------------------------- WAV IO


def read_wav_mono(path: str) -> tuple[int, list[float]]:
    with wave.open(path, "rb") as w:
        rate = w.getframerate()
        channels = w.getnchannels()
        width = w.getsampwidth()
        raw = w.readframes(w.getnframes())
    if width != 2:
        die(f"unsupported sample width {width * 8} bit in {path}")
    samples = array.array("h")
    samples.frombytes(raw)
    if channels > 1:
        samples = array.array(
            "h", [samples[i] for i in range(0, len(samples), channels)]
        )
    return rate, [s / 32768.0 for s in samples]


def write_wav_mono(path: str, rate: int, samples: list[float]) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    ints = array.array("h")
    for s in samples:
        v = int(s * 32767.0 + (0.5 if s >= 0 else -0.5))
        ints.append(max(-32768, min(32767, v)))
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(ints.tobytes())


def resample_linear(samples: list[float], src_rate: int, dst_rate: int) -> list[float]:
    """Deterministic linear-interpolation resampler (derived-asset DSP only)."""
    if src_rate == dst_rate or not samples:
        return list(samples)
    n_out = int(len(samples) * dst_rate / src_rate)
    step = src_rate / dst_rate
    out: list[float] = []
    for i in range(n_out):
        pos = i * step
        i0 = int(pos)
        frac = pos - i0
        s0 = samples[i0]
        s1 = samples[min(i0 + 1, len(samples) - 1)]
        out.append(s0 + (s1 - s0) * frac)
    return out


def rms(samples: list[float]) -> float:
    if not samples:
        return 0.0
    return math.sqrt(sum(s * s for s in samples) / len(samples))


# ------------------------------------------------------------- derived assets


def derive_attenuate(spec: dict, corpus_root: str) -> tuple[int, list[float]]:
    rate, samples = read_wav_mono(os.path.join(corpus_root, spec["source"]))
    gain = 10.0 ** (float(spec["attenuate_db"]) / 20.0)
    return rate, [s * gain for s in samples]


def derive_mix_at_snr(spec: dict, corpus_root: str) -> tuple[int, list[float]]:
    """Mix a speech window with looped noise at an exact SNR (dB), padded with
    digital silence so the VAD hangover splits deterministically."""
    s_rate, s_all = read_wav_mono(os.path.join(corpus_root, spec["speech_source"]))
    n_rate, n_all = read_wav_mono(os.path.join(corpus_root, spec["noise_source"]))
    noise = resample_linear(n_all, n_rate, s_rate)

    off = int(spec["speech_offset_ms"] * s_rate / 1000)
    dur = int(spec["speech_duration_ms"] * s_rate / 1000)
    speech = s_all[off : off + dur]

    # Loop the noise to cover the speech window, then scale it for the exact SNR.
    looped: list[float] = []
    while len(looped) < len(speech):
        looped.extend(noise[: max(1, len(speech) - len(looped))])
    looped = looped[: len(speech)]
    p_s = rms(speech)
    p_n = rms(looped)
    if p_s <= 0 or p_n <= 0:
        die("mix_at_snr: degenerate speech/noise power")
    gain = p_s / (p_n * 10.0 ** (float(spec["snr_db"]) / 20.0))
    mixed = [a + b * gain for a, b in zip(speech, looped)]

    lead = [0.0] * int(spec.get("lead_silence_ms", 0) * s_rate / 1000)
    tail = [0.0] * int(spec.get("tail_silence_ms", 0) * s_rate / 1000)
    return s_rate, lead + mixed + tail


def derive_room_tone(spec: dict) -> tuple[int, list[float]]:
    """Deterministic LCG room tone at a fixed RMS level (no random module)."""
    rate = int(spec["sample_rate"])
    total = int(spec["duration_s"]) * rate
    target_rms = 10.0 ** (float(spec["rms_dbfs"]) / 20.0)
    state = int(spec["seed"]) & 0x7FFFFFFF
    samples: list[float] = []
    for _ in range(total):
        state = (state * 1103515245 + 12345) & 0x7FFFFFFF
        # Uniform (-1, 1) from the top bits, then normalize to the target RMS
        # (uniform noise RMS = amplitude / sqrt(3)).
        u = ((state >> 8) & 0xFFFF) / 32768.0 - 1.0
        samples.append(u * target_rms / (1.0 / math.sqrt(3.0)))
    return rate, samples


def main() -> int:
    root = DEFAULT_ROOT
    manifest_path = os.path.join(root, "eval", "corpus_manifest.toml")
    if not os.path.isfile(manifest_path):
        die(f"manifest not found at {manifest_path}")
    manifest = load_manifest(manifest_path)

    out_root = DEFAULT_OUT
    os.makedirs(out_root, exist_ok=True)

    files = manifest.get("files", [])
    derived = manifest.get("derived", [])
    budget = int(manifest.get("max_downloaded_bytes", 0))

    total_bytes = sum(int(f["bytes"]) for f in files)
    if total_bytes > budget:
        die(f"manifest downloads total {total_bytes} bytes > {budget} byte budget")
    print(
        f"==> Mimir eval corpus: {len(files)} pinned downloads "
        f"({total_bytes / 1_048_576:.1f} MiB / {budget / 1_048_576:.0f} MiB budget), "
        f"{len(derived)} derived assets -> {out_root}"
    )

    for f in files:
        download(
            f["url"],
            os.path.join(out_root, f["path"]),
            f["sha256"],
            int(f["bytes"]),
        )

    print("==> Synthesizing deterministic derived assets (no network)...")
    for d in derived:
        dest = os.path.join(out_root, d["path"])
        op = d["op"]
        if op == "attenuate":
            rate, samples = derive_attenuate(d, out_root)
        elif op == "mix_at_snr":
            rate, samples = derive_mix_at_snr(d, out_root)
        elif op == "synth_room_tone":
            rate, samples = derive_room_tone(d)
        else:
            die(f"unknown derived op '{op}'")
        write_wav_mono(dest, rate, samples)
        print(
            f"  [gen] {d['path']} ({rate} Hz, {len(samples) / rate:.1f} s, "
            f"rms {20 * math.log10(max(rms(samples), 1e-9)):.1f} dBFS)"
        )

    # Corpus index: digest of every file, downloads and derived alike.
    index = {
        "corpus_id": manifest.get("corpus_id"),
        "schema_version": int(manifest.get("schema_version", 1)),
        "downloaded_bytes": total_bytes,
        "files": {},
    }
    for f in files:
        p = os.path.join(out_root, f["path"])
        got = sha256_file(p)
        if got != f["sha256"]:
            die(f"post-download integrity failure for {p}")
        index["files"][f["path"]] = {
            "sha256": got,
            "origin": "download",
            "category": f.get("category", ""),
        }
    for d in derived:
        p = os.path.join(out_root, d["path"])
        index["files"][d["path"]] = {
            "sha256": sha256_file(p),
            "origin": "derived",
            "op": d["op"],
            "category": "derived",
        }
    index_path = os.path.join(out_root, "_corpus_index.json")
    with open(index_path, "w", encoding="utf-8") as fh:
        json.dump(index, fh, indent=2, sort_keys=True)
        fh.write("\n")

    total_disk = sum(
        os.path.getsize(os.path.join(out_root, p)) for p in index["files"]
    )
    print(
        f"==> Corpus ready: {len(index['files'])} files, "
        f"{total_disk / 1_048_576:.1f} MiB on disk, index at {index_path}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
