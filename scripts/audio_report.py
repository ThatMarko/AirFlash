"""Compare PCM taps to prove (or disprove) bit-exact passthrough.

`wrap` turns the engine's raw little-endian tap (``AIRFLASH_PCM_DUMP``) plus its
JSON sidecar into a WAV any analyser can open. `compare` reports level and
per-octave differences between two files and, when the lengths match, the
residual left after subtracting one from the other.

The interesting answer is usually the loudest one: ``identical`` says whether
every sample matched, and ``max_difference_lsb`` says how far apart they were
when they did not.
"""

from __future__ import annotations

import argparse
import json
import sys
import wave
from pathlib import Path

import numpy as np

# One-third of an octave is fine for reporting, but the bands below are octaves:
# they line up with how a listener describes "more air" or "less body".
BAND_CENTERS = (125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0)


def _read_pcm(path: Path) -> tuple[np.ndarray, int]:
    """Exact little-endian 16-bit or 32-bit PCM codes plus the sample rate."""
    with wave.open(str(path), "rb") as handle:
        channels, width, rate, frames = (
            handle.getnchannels(),
            handle.getsampwidth(),
            handle.getframerate(),
            handle.getnframes(),
        )
        # wave rounds a partial frame down in getnframes(). Ask for one
        # more to detect that case as well as a truncated data chunk.
        raw = handle.readframes(frames + 1)
        if len(raw) != frames * channels * width:
            raise ValueError("incomplete PCM data in WAV file")
    if width == 2:
        codes = np.frombuffer(raw, dtype="<i2")
    elif width == 4:
        codes = np.frombuffer(raw, dtype="<i4")
    else:
        raise ValueError(f"unsupported sample width {width} bytes")
    return codes.reshape(-1, channels), rate


def _normalize(codes: np.ndarray) -> np.ndarray:
    """Scale exact PCM codes to normalized float64 samples for level analysis."""
    return codes.astype(np.float64) / float(1 << (codes.dtype.itemsize * 8 - 1))


def read_wav(path: Path) -> tuple[np.ndarray, int]:
    """Normalized float64 frames plus the sample rate."""
    codes, rate = _read_pcm(path)
    return _normalize(codes), rate


def _read_raw_codes(path: Path, sidecar: Path) -> tuple[np.ndarray, int]:
    spec = json.loads(sidecar.read_text(encoding="utf-8"))
    channels, bits = int(spec["channels"]), int(spec["bits"])
    rate = int(spec["rate"])
    if channels <= 0:
        raise ValueError(f"channel count must be positive, got {channels}")
    if rate <= 0:
        raise ValueError(f"sample rate must be positive, got {rate}")
    if bits not in (16, 32):
        raise ValueError(f"only 16-bit and 32-bit taps are supported, got {bits}")
    data = path.read_bytes()
    frames, remainder = divmod(len(data), channels * (bits // 8))
    if remainder:
        raise ValueError("incomplete PCM frame in raw tap")
    # DumpWriter starts at zero and publishes its final count on drop.
    # Older sidecars have no count. Neither can certify completeness.
    declared = spec.get("frames", 0)
    if type(declared) is not int or declared not in (0, frames):
        raise ValueError(f"raw PCM frame count {frames} does not match sidecar {declared!r}")
    codes = np.frombuffer(data, dtype="<i2" if bits == 16 else "<i4")
    return codes.reshape(-1, channels), rate


def read_raw(path: Path, sidecar: Path) -> tuple[np.ndarray, int]:
    """Read an ``AIRFLASH_PCM_DUMP`` tap as normalized float64 frames and rate."""
    codes, rate = _read_raw_codes(path, sidecar)
    return _normalize(codes), rate


def wrap(raw: Path, out: Path) -> dict:
    """Write the tap as a WAV next to its sidecar and return a short summary."""
    sidecar = raw.with_suffix(".json")
    codes, rate = _read_raw_codes(raw, sidecar)
    with wave.open(str(out), "wb") as handle:
        handle.setnchannels(codes.shape[1])
        handle.setsampwidth(codes.dtype.itemsize)
        handle.setframerate(rate)
        handle.writeframes(codes.tobytes())
    return {"wav": str(out), "rate": rate, "frames": int(codes.shape[0])}


def band_levels(data: np.ndarray, rate: int) -> dict[str, float]:
    """Relative octave-band power in dB from the Hann-windowed mono spectrum."""
    mono = data.mean(axis=1)
    if len(mono) == 0:
        return {}
    window = np.hanning(len(mono))
    spectrum = np.abs(np.fft.rfft(mono * window)) ** 2
    frequencies = np.fft.rfftfreq(len(mono), 1.0 / rate)
    total = float(spectrum.sum()) or 1.0
    levels = {}
    for center in BAND_CENTERS:
        low, high = center / np.sqrt(2.0), center * np.sqrt(2.0)
        mask = (frequencies >= low) & (frequencies < high)
        share = float(spectrum[mask].sum()) / total
        levels[f"{center:.0f}"] = float(10.0 * np.log10(max(share, 1e-15)))
    return levels


def compare(first: Path, second: Path) -> dict:
    """Level, band and null-residual differences between two captures."""
    codes_a, rate_a = _read_pcm(first)
    codes_b, rate_b = _read_pcm(second)
    if rate_a != rate_b:
        raise ValueError(f"sample rates differ: {rate_a} vs {rate_b}")
    bits_a, bits_b = codes_a.dtype.itemsize * 8, codes_b.dtype.itemsize * 8
    if bits_a != bits_b:
        raise ValueError(f"sample widths differ: {bits_a} vs {bits_b} bits")
    channels_a, channels_b = codes_a.shape[1], codes_b.shape[1]
    if channels_a != channels_b:
        raise ValueError(f"channel counts differ: {channels_a} vs {channels_b}")
    a, b = _normalize(codes_a), _normalize(codes_b)
    frames = min(codes_a.shape[0], codes_b.shape[0])
    identical = codes_a.shape == codes_b.shape and bool(np.array_equal(codes_a, codes_b))
    overlap_a, overlap_b = a[:frames], b[:frames]
    rms_a = float(np.sqrt(np.mean(overlap_a**2))) if frames else 0.0
    rms_b = float(np.sqrt(np.mean(overlap_b**2))) if frames else 0.0
    band_a, band_b = band_levels(overlap_a, rate_a), band_levels(overlap_b, rate_b)
    residual = overlap_a - overlap_b
    difference = {
        "identical": identical,
        "rate": rate_a,
        "bits": bits_a,
        "frames": [int(codes_a.shape[0]), int(codes_b.shape[0])],
    }
    if frames:
        max_delta = 0
        for start in range(0, frames, 65_536):
            stop = min(start + 65_536, frames)
            delta = codes_a[start:stop].astype(np.int64) - codes_b[start:stop].astype(np.int64)
            max_delta = max(max_delta, int(np.max(np.abs(delta))))
        difference["max_difference_lsb"] = max_delta
        if rms_a > 0:
            residual_rms = float(np.sqrt(np.mean(residual**2)))
            difference["null_db"] = float(20.0 * np.log10(max(residual_rms, 1e-12) / rms_a))
    if rms_a > 0 and rms_b > 0:
        difference["level_delta_db"] = float(20.0 * np.log10(rms_b / rms_a))
    difference["bands"] = {
        name: round(band_b[name] - band_a[name], 2) for name in band_a if name in band_b
    }
    return difference


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    wrap_parser = commands.add_parser("wrap", help="raw tap + sidecar -> WAV")
    wrap_parser.add_argument("raw", type=Path)
    wrap_parser.add_argument("out", type=Path)
    compare_parser = commands.add_parser("compare", help="two WAVs -> level/band/null report")
    compare_parser.add_argument("first", type=Path)
    compare_parser.add_argument("second", type=Path)
    compare_parser.add_argument("--json", action="store_true", help="print the full report as JSON")
    args = parser.parse_args(argv)
    if args.command == "wrap":
        print(json.dumps(wrap(args.raw, args.out), ensure_ascii=False))
        return 0
    report = compare(args.first, args.second)
    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
        return 0
    print(
        f"identical: {report['identical']}  frames: {report['frames']}  rate: {report['rate']} Hz"
    )
    if "level_delta_db" in report:
        print(f"level: {report['level_delta_db']:+.2f} dB")
    if "null_db" in report:
        print(
            f"null residual: {report['null_db']:.1f} dB re the first file; "
            f"max {report['max_difference_lsb']} LSB"
        )
    elif "max_difference_lsb" in report:
        print(f"max difference: {report['max_difference_lsb']} LSB")
    for name, delta in report["bands"].items():
        print(f"  {name:>6} Hz band: {delta:+.2f} dB")
    return 0


if __name__ == "__main__":
    sys.exit(main())
