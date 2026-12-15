import { describe, expect, test } from "bun:test";
import {
  AUDIO_WAVEFORM_EXTS,
  getAudioPeaks,
  isAudioWaveformPath,
} from "./ipc";
import {
  clampWaveformPeak,
  formatAudioDuration,
  waveformBars,
} from "./views/WheelView";

describe("waveformBars geometry helper", () => {
  test("maps one centred bar per peak", () => {
    const bars = waveformBars([0, 0.5, 1], 90, 100, 0);
    expect(bars).toHaveLength(3);
    expect(bars[0].height).toBe(2);
    expect(bars[1].height).toBe(50);
    expect(bars[2].height).toBe(100);
    for (const bar of bars) {
      expect(bar.y + bar.height / 2).toBeCloseTo(50);
      expect(bar.width).toBe(30);
    }
    expect(bars[0].x).toBeLessThan(bars[1].x);
    expect(bars[1].x).toBeLessThan(bars[2].x);
  });

  test("clamps peaks and drops non-finite values", () => {
    expect(clampWaveformPeak(-1)).toBe(0);
    expect(clampWaveformPeak(2)).toBe(1);
    expect(clampWaveformPeak(Number.NaN)).toBe(0);
    expect(clampWaveformPeak(Number.POSITIVE_INFINITY)).toBe(0);
    const bars = waveformBars([1.7, Number.NaN, -0.2], 90, 40);
    expect(bars).toHaveLength(2);
    expect(bars[0].height).toBe(40);
    expect(bars[1].height).toBe(2);
  });

  test("returns no bars for empty input or degenerate size", () => {
    expect(waveformBars([], 100, 100)).toEqual([]);
    expect(waveformBars([0.5], 0, 100)).toEqual([]);
    expect(waveformBars([0.5], 100, 0)).toEqual([]);
  });

  test("formats durations as m:ss", () => {
    expect(formatAudioDuration(0)).toBe("0:00");
    expect(formatAudioDuration(65)).toBe("1:05");
    expect(formatAudioDuration(3661)).toBe("1:01:01");
    expect(formatAudioDuration(Number.NaN)).toBe("0:00");
  });
});

describe("audio waveform path detection + mock", () => {
  test("recognises audio extensions only", () => {
    expect(isAudioWaveformPath("/tmp/song.MP3")).toBe(true);
    expect(isAudioWaveformPath("/tmp/voice.wav")).toBe(true);
    expect(isAudioWaveformPath("/tmp/photo.png")).toBe(false);
    expect(isAudioWaveformPath("/tmp/movie.mp4")).toBe(false);
    expect(AUDIO_WAVEFORM_EXTS.has("flac")).toBe(true);
  });

  test("mock getAudioPeaks returns clamped peaks", async () => {
    const res = await getAudioPeaks("/tmp/song.mp3", 8);
    expect(res.ok).toBe(true);
    expect(res.peaks).toHaveLength(8);
    expect(res.buckets).toBe(8);
    expect(res.durationSeconds).toBeGreaterThan(0);
    for (const peak of res.peaks) {
      expect(Number.isFinite(peak)).toBe(true);
      expect(peak).toBeGreaterThanOrEqual(0);
      expect(peak).toBeLessThanOrEqual(1);
    }
    const many = await getAudioPeaks("/tmp/song.mp3", 99999);
    expect(many.peaks).toHaveLength(1024);
  });
});
