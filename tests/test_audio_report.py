"""Check the PCM tap report against signals with known level and band changes."""

import json
import wave

import numpy as np
import pytest

from scripts.audio_report import compare, main, wrap


def write_wav(path, data, rate=44100):
    codes = np.clip(np.round(np.asarray(data) * 32768.0), -32768, 32767).astype("<i2")
    channels = codes.shape[1] if codes.ndim > 1 else 1
    with wave.open(str(path), "wb") as handle:
        handle.setnchannels(channels)
        handle.setsampwidth(2)
        handle.setframerate(rate)
        handle.writeframes(codes.reshape(-1).tobytes())
    return path


def write_pcm_wav(path, codes, rate=44100):
    array = np.asarray(codes)
    if array.ndim == 1:
        array = array.reshape(-1, 1)
    dtype = array.dtype.newbyteorder("<")
    with wave.open(str(path), "wb") as handle:
        handle.setnchannels(array.shape[1])
        handle.setsampwidth(dtype.itemsize)
        handle.setframerate(rate)
        handle.writeframes(np.ascontiguousarray(array, dtype=dtype).tobytes())
    return path


def tone(frequency, amplitude=0.25, rate=44100, seconds=0.5):
    t = np.arange(int(rate * seconds)) / rate
    return np.stack([amplitude * np.sin(2 * np.pi * frequency * t)] * 2, axis=1)


def test_compare_rejects_truncated_wav_even_when_remaining_samples_match(tmp_path):
    complete = write_pcm_wav(tmp_path / "good.wav", np.zeros((3, 2), dtype="<i2"))
    short = write_pcm_wav(tmp_path / "short.wav", np.zeros((4, 2), dtype="<i2"))
    short.write_bytes(short.read_bytes()[:-4])
    with pytest.raises(ValueError, match="incomplete PCM"):
        compare(complete, short)


def test_wrap_rejects_partial_stereo_frame_before_creating_wav(tmp_path):
    raw = tmp_path / "tap.raw"
    raw.write_bytes(bytes(6))
    raw.with_suffix(".json").write_text('{"channels":2,"rate":44100,"bits":16}')
    target = tmp_path / "tap.wav"
    with pytest.raises(ValueError, match="incomplete PCM"):
        wrap(raw, target)
    assert not target.exists()


@pytest.mark.parametrize("declared", [2, 4, -1, 3.5, True])
def test_wrap_rejects_a_mismatched_or_invalid_final_frame_count(tmp_path, declared):
    raw = tmp_path / "tap.raw"
    raw.write_bytes(bytes(12))
    raw.with_suffix(".json").write_text(
        json.dumps({"channels": 2, "rate": 44100, "bits": 16, "frames": declared})
    )
    with pytest.raises(ValueError, match="frame count"):
        wrap(raw, tmp_path / "tap.wav")


@pytest.mark.parametrize("extra", [{}, {"frames": 0}, {"frames": 3}])
def test_wrap_accepts_legacy_in_progress_and_complete_taps(tmp_path, extra):
    raw = tmp_path / "tap.raw"
    raw.write_bytes(bytes(12))
    raw.with_suffix(".json").write_text(
        json.dumps({"channels": 2, "rate": 44100, "bits": 16, **extra})
    )
    assert wrap(raw, tmp_path / "tap.wav")["frames"] == 3


def test_wrap_reproduces_the_raw_tap(tmp_path):
    rate, frames = 44100, 1024
    codes = ((np.arange(frames * 2) * 37) % 40000 - 20000).astype("<i2")
    raw = tmp_path / "tap.raw"
    raw.write_bytes(codes.tobytes())
    raw.with_suffix(".json").write_text(
        json.dumps({"rate": rate, "channels": 2, "bits": 16, "frames": frames, "capped": False}),
        encoding="utf-8",
    )
    summary = wrap(raw, tmp_path / "tap.wav")
    assert summary == {"wav": str(tmp_path / "tap.wav"), "rate": rate, "frames": frames}
    with wave.open(str(tmp_path / "tap.wav"), "rb") as handle:
        assert handle.getframerate() == rate
        assert handle.getnchannels() == 2
        assert handle.getnframes() == frames
        assert handle.readframes(frames) == codes.tobytes()


def test_identical_files_report_as_identical(tmp_path):
    first = write_wav(tmp_path / "a.wav", tone(1000))
    second = write_wav(tmp_path / "b.wav", tone(1000))
    report = compare(first, second)
    assert report["identical"] is True
    assert report["max_difference_lsb"] == 0
    assert report["null_db"] < -100
    assert abs(report["level_delta_db"]) < 0.01


def test_a_level_change_and_a_band_change_show_up(tmp_path):
    reference = tone(1000) + tone(12000, amplitude=0.25)
    quieter = reference * 0.5
    first = write_wav(tmp_path / "reference.wav", reference)
    second = write_wav(tmp_path / "quieter.wav", quieter)
    report = compare(first, second)
    assert report["identical"] is False
    assert -6.1 < report["level_delta_db"] < -5.9
    assert report["null_db"] > -10.0


def test_a_single_lsb_difference_is_reported_rather_than_hidden(tmp_path):
    reference = tone(1000)
    altered = reference.copy()
    altered[100, 0] += 1.0 / 32768.0
    first = write_wav(tmp_path / "reference.wav", reference)
    second = write_wav(tmp_path / "altered.wav", altered)
    report = compare(first, second)
    assert report["identical"] is False
    assert report["max_difference_lsb"] == 1


def test_the_high_band_only_moves_for_high_frequency_content(tmp_path):
    low = write_wav(tmp_path / "low.wav", tone(1000))
    low_again = write_wav(tmp_path / "low_again.wav", tone(1000))
    assert abs(compare(low, low_again)["bands"]["16000"]) < 0.01
    filtered = tone(1000) + tone(16000, amplitude=0.0025)
    high = write_wav(tmp_path / "high.wav", filtered)
    assert compare(low, high)["bands"]["16000"] > 6.0


def test_32bit_single_lsb_difference_is_reported_exactly(tmp_path):
    baseline = np.full((64, 2), 1_000_000, dtype="<i4")
    altered = baseline.copy()
    altered[10, 1] += 1
    first = write_pcm_wav(tmp_path / "a.wav", baseline)
    second = write_pcm_wav(tmp_path / "b.wav", altered)
    report = compare(first, second)
    assert report["identical"] is False
    assert report["bits"] == 32
    assert report["max_difference_lsb"] == 1


def test_32bit_difference_is_reported_in_native_lsb_not_16bit_units(tmp_path):
    baseline = np.full((64, 2), 2_000_000, dtype="<i4")
    altered = baseline.copy()
    altered[5, 0] += 65_537
    first = write_pcm_wav(tmp_path / "a.wav", baseline)
    second = write_pcm_wav(tmp_path / "b.wav", altered)
    report = compare(first, second)
    assert report["identical"] is False
    assert report["bits"] == 32
    assert report["max_difference_lsb"] == 65_537


def test_32bit_extreme_samples_use_64bit_difference(tmp_path):
    first_codes = np.full((64, 2), 12_345, dtype="<i4")
    second_codes = first_codes.copy()
    first_codes[0, 0] = -2_147_483_648
    second_codes[0, 0] = 2_147_483_647
    first = write_pcm_wav(tmp_path / "a.wav", first_codes)
    second = write_pcm_wav(tmp_path / "b.wav", second_codes)
    report = compare(first, second)
    assert report["identical"] is False
    assert report["bits"] == 32
    assert report["max_difference_lsb"] == 4_294_967_295


@pytest.mark.parametrize(
    ("dtype", "bits", "sample"),
    [("<i2", 16, 1234), ("<i4", 32, 1_234_567)],
)
def test_silent_reference_still_reports_max_difference_lsb(tmp_path, dtype, bits, sample):
    silent = np.zeros((64, 2), dtype=dtype)
    loud = silent.copy()
    loud[7, 1] = sample
    first = write_pcm_wav(tmp_path / "silent.wav", silent)
    second = write_pcm_wav(tmp_path / "loud.wav", loud)
    report = compare(first, second)
    assert report["identical"] is False
    assert report["bits"] == bits
    assert "null_db" not in report
    assert "level_delta_db" not in report
    assert report["max_difference_lsb"] == sample


def test_both_silent_captures_report_zero_max_difference(tmp_path):
    silent = np.zeros((64, 2), dtype="<i2")
    first = write_pcm_wav(tmp_path / "a.wav", silent)
    second = write_pcm_wav(tmp_path / "b.wav", silent)
    report = compare(first, second)
    assert report["identical"] is True
    assert report["max_difference_lsb"] == 0
    assert "null_db" not in report


def test_wrap_preserves_32bit_tap_exactly(tmp_path):
    rate, frames = 48000, 777
    codes = (
        np.arange(frames * 2, dtype=np.int64) * 1_000_003 % 4_000_000_000 - 2_000_000_000
    ).astype("<i4")
    raw = tmp_path / "tap.raw"
    raw.write_bytes(codes.tobytes())
    raw.with_suffix(".json").write_text(
        json.dumps({"rate": rate, "channels": 2, "bits": 32, "frames": frames, "capped": False}),
        encoding="utf-8",
    )
    summary = wrap(raw, tmp_path / "tap.wav")
    assert summary == {"wav": str(tmp_path / "tap.wav"), "rate": rate, "frames": frames}
    with wave.open(str(tmp_path / "tap.wav"), "rb") as handle:
        assert handle.getframerate() == rate
        assert handle.getnchannels() == 2
        assert handle.getsampwidth() == 4
        assert handle.getnframes() == frames
        assert handle.readframes(frames) == codes.tobytes()


def test_compare_rejects_mismatched_sample_widths(tmp_path):
    sixteen = write_pcm_wav(tmp_path / "16.wav", np.zeros((16, 2), dtype="<i2"))
    thirty_two = write_pcm_wav(tmp_path / "32.wav", np.zeros((16, 2), dtype="<i4"))
    with pytest.raises(ValueError, match="sample widths differ"):
        compare(sixteen, thirty_two)


@pytest.mark.parametrize(("channels", "rate"), [(0, 48000), (-1, 48000), (2, 0), (2, -48000)])
def test_wrap_rejects_invalid_raw_layout(tmp_path, channels, rate):
    raw = tmp_path / "tap.raw"
    raw.write_bytes(b"\x00\x00" * 8)
    raw.with_suffix(".json").write_text(
        json.dumps({"rate": rate, "channels": channels, "bits": 16, "frames": 4}),
        encoding="utf-8",
    )
    with pytest.raises(ValueError):
        wrap(raw, tmp_path / "tap.wav")


@pytest.mark.parametrize(("first_channels", "second_channels"), [(1, 2), (2, 1)])
def test_compare_rejects_mismatched_channel_counts(tmp_path, first_channels, second_channels):
    first = write_pcm_wav(
        tmp_path / "first.wav", np.zeros((16, first_channels), dtype="<i2")
    )
    second = write_pcm_wav(
        tmp_path / "second.wav", np.zeros((16, second_channels), dtype="<i2")
    )
    with pytest.raises(ValueError, match="channel counts differ"):
        compare(first, second)


def test_human_report_prints_max_difference_for_silent_reference(tmp_path, capsys):
    silent = write_pcm_wav(tmp_path / "silent.wav", np.zeros((64, 2), dtype="<i2"))
    loud = np.zeros((64, 2), dtype="<i2")
    loud[1, 0] = 321
    second = write_pcm_wav(tmp_path / "loud.wav", loud)
    assert main(["compare", str(silent), str(second)]) == 0
    output = capsys.readouterr().out
    assert "max difference: 321 LSB" in output
    assert "null residual" not in output
