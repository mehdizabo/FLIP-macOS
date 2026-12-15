import { describe, expect, test } from "bun:test";
import { UI_ICONS, getFormatMeta } from "./icons";

// Extended FFmpeg targets must not fall back to the generic document icon on the wheel.
describe("extended media and subtitle targets", () => {
  test("audio containers use the audio icon", () => {
    for (const fmt of ["AC3", "EAC3", "WV", "MP2", "AU", "VOC", "MKA", "DTS", "RA", "WMA"]) {
      expect(getFormatMeta(fmt).iconSvg).toBe(UI_ICONS.audio);
    }
  });
  test("video containers use the video icon", () => {
    for (const fmt of [
      "3GP", "TS", "M2TS", "FLV", "F4V", "ASF", "VOB", "WMV", "OGV", "RM",
      "HEVC", "MPEG", "MPG", "DIVX", "XVID", "RMVB",
    ]) {
      expect(getFormatMeta(fmt).iconSvg).toBe(UI_ICONS.video);
    }
  });
  test("new data formats use the spreadsheet/data icon", () => {
    for (const fmt of ["TSV", "INI", "JSONL"]) {
      expect(getFormatMeta(fmt).iconSvg).toBe(UI_ICONS.spreadsheet);
    }
  });
  test("subtitle formats use the transcribe icon and keep their label", () => {
    for (const fmt of ["SRT", "VTT", "ASS"]) {
      const meta = getFormatMeta(fmt);
      expect(meta.iconSvg).toBe(UI_ICONS.transcribe);
      expect(meta.shortLabel).toBe(fmt);
    }
  });
});
