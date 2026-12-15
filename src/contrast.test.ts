import { describe, expect, test } from "bun:test";
import {
  contrastRatio,
  normalizeHexColor,
  parseHexColor,
  readableTextColor,
  relativeLuminance,
  suggestedTextBackgroundPair,
  wcagGrade,
} from "./contrast";

describe("hex parsing", () => {
  test("parses #RGB and #RRGGBB, with or without '#'", () => {
    expect(parseHexColor("#FFF")).toEqual({ r: 255, g: 255, b: 255 });
    expect(parseHexColor("000")).toEqual({ r: 0, g: 0, b: 0 });
    expect(parseHexColor("#1a2B3c")).toEqual({ r: 26, g: 43, b: 60 });
    expect(parseHexColor("FFB547")).toEqual({ r: 255, g: 181, b: 71 });
  });

  test("rejects invalid input", () => {
    expect(parseHexColor("")).toBeNull();
    expect(parseHexColor("#12345")).toBeNull();
    expect(parseHexColor("#GGGGGG")).toBeNull();
    expect(parseHexColor("red")).toBeNull();
  });

  test("normalizes to uppercase #RRGGBB", () => {
    expect(normalizeHexColor("#abc")).toBe("#AABBCC");
    expect(normalizeHexColor("ffb547")).toBe("#FFB547");
    expect(normalizeHexColor("#1a2b3c")).toBe("#1A2B3C");
    expect(normalizeHexColor("bogus")).toBeNull();
  });
});

describe("relative luminance", () => {
  test("black is 0 and white is 1", () => {
    expect(relativeLuminance("#000000")).toBeCloseTo(0, 6);
    expect(relativeLuminance("#FFFFFF")).toBeCloseTo(1, 6);
  });

  test("mid grey sits between black and white", () => {
    const grey = relativeLuminance("#808080");
    expect(grey).toBeGreaterThan(0);
    expect(grey).toBeLessThan(1);
    expect(grey).toBeCloseTo(0.2159, 3);
  });
});

describe("contrastRatio (WCAG formula)", () => {
  test("black on white is 21:1, in both directions", () => {
    expect(contrastRatio("#000000", "#FFFFFF")).toBeCloseTo(21, 4);
    expect(contrastRatio("#FFFFFF", "#000000")).toBeCloseTo(21, 4);
  });

  test("a colour against itself is 1:1", () => {
    expect(contrastRatio("#2997FF", "#2997FF")).toBe(1);
    expect(contrastRatio("#808080", "#808080")).toBe(1);
  });

  test("matches the known WCAG example #767676 on white (~4.54)", () => {
    expect(contrastRatio("#767676", "#FFFFFF")).toBeCloseTo(4.54, 1);
  });

  test("invalid colours read as 1", () => {
    expect(contrastRatio("#FFFFFF", "bogus")).toBe(1);
    expect(contrastRatio("", "#FFFFFF")).toBe(1);
  });
});

describe("wcagGrade thresholds", () => {
  test("AAA >= 7, AA >= 4.5, AA Large >= 3, FAIL below", () => {
    expect(wcagGrade(21)).toEqual({ grade: "AAA", label: "AAA" });
    expect(wcagGrade(7)).toEqual({ grade: "AAA", label: "AAA" });
    expect(wcagGrade(6.99).grade).toBe("AA");
    expect(wcagGrade(4.5).grade).toBe("AA");
    expect(wcagGrade(4.49).grade).toBe("AA_LARGE");
    expect(wcagGrade(3).grade).toBe("AA_LARGE");
    expect(wcagGrade(2.99).grade).toBe("FAIL");
    expect(wcagGrade(1).grade).toBe("FAIL");
    expect(wcagGrade(Number.NaN).grade).toBe("FAIL");
    expect(wcagGrade(3).label).toBe("AA Large");
  });
});

describe("readableTextColor and suggestedTextBackgroundPair", () => {
  test("picks black text on light swatches and white text on dark ones", () => {
    expect(readableTextColor("#FFFFFF")).toBe("#000000");
    expect(readableTextColor("#000000")).toBe("#FFFFFF");
    expect(readableTextColor("#FFB547")).toBe("#000000");
    expect(readableTextColor("bogus")).toBe("#FFFFFF");
  });

  test("pairs the darkest swatch as text on the lightest as background", () => {
    expect(suggestedTextBackgroundPair(["#FFFFFF", "#000000", "#808080"])).toEqual({
      text: "#000000",
      background: "#FFFFFF",
    });
    expect(suggestedTextBackgroundPair(["#123456"])).toEqual({
      text: "#123456",
      background: "#123456",
    });
    expect(suggestedTextBackgroundPair([])).toBeNull();
    expect(suggestedTextBackgroundPair(["bogus"])).toBeNull();
  });
});
