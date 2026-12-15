/**
 * WCAG 2.x contrast helpers for the palette typographic probe (FLIP 0.6.0 parity).
 *
 * Pure colour maths: hex parsing/normalisation, sRGB relative luminance and the
 * contrast ratio `(L1 + 0.05) / (L2 + 0.05)`, plus the AAA / AA / AA Large / FAIL
 * grading used by the badge under the palette strip.
 */

export type WcagGrade = "AAA" | "AA" | "AA_LARGE" | "FAIL";

export interface ContrastGrade {
  grade: WcagGrade;
  /** Human label for the grade ("AAA", "AA", "AA Large", "FAIL"). */
  label: string;
}

export interface RgbColor {
  r: number;
  g: number;
  b: number;
}

/** Parses `#RGB`, `#RRGGBB` (with or without the leading `#`); returns null otherwise. */
export function parseHexColor(hex: string): RgbColor | null {
  const clean = (hex ?? "").trim().replace(/^#/, "");
  if (/^[0-9a-fA-F]{3}$/.test(clean)) {
    return {
      r: parseInt(clean[0] + clean[0], 16),
      g: parseInt(clean[1] + clean[1], 16),
      b: parseInt(clean[2] + clean[2], 16),
    };
  }
  if (/^[0-9a-fA-F]{6}$/.test(clean)) {
    return {
      r: parseInt(clean.slice(0, 2), 16),
      g: parseInt(clean.slice(2, 4), 16),
      b: parseInt(clean.slice(4, 6), 16),
    };
  }
  return null;
}

/** Normalises any accepted hex form to uppercase `#RRGGBB`; null when unparseable. */
export function normalizeHexColor(hex: string): string | null {
  const rgb = parseHexColor(hex);
  if (!rgb) return null;
  const part = (n: number) => n.toString(16).toUpperCase().padStart(2, "0");
  return `#${part(rgb.r)}${part(rgb.g)}${part(rgb.b)}`;
}

function linearize(channel: number): number {
  const c = channel / 255;
  return c <= 0.03928 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
}

/** WCAG relative luminance of an sRGB colour (0 = black, 1 = white). */
export function relativeLuminance(hex: string): number {
  const rgb = parseHexColor(hex);
  if (!rgb) return 0;
  return 0.2126 * linearize(rgb.r) + 0.7152 * linearize(rgb.g) + 0.0722 * linearize(rgb.b);
}

/** WCAG contrast ratio between two colours, always in [1, 21]. Invalid input reads as 1. */
export function contrastRatio(foregroundHex: string, backgroundHex: string): number {
  if (!parseHexColor(foregroundHex) || !parseHexColor(backgroundHex)) return 1;
  const l1 = relativeLuminance(foregroundHex);
  const l2 = relativeLuminance(backgroundHex);
  const lighter = Math.max(l1, l2);
  const darker = Math.min(l1, l2);
  return (lighter + 0.05) / (darker + 0.05);
}

/** AAA ≥ 7, AA ≥ 4.5, AA Large ≥ 3, otherwise FAIL. Non-finite ratios grade as FAIL. */
export function wcagGrade(ratio: number): ContrastGrade {
  if (!Number.isFinite(ratio)) return { grade: "FAIL", label: "FAIL" };
  if (ratio >= 7) return { grade: "AAA", label: "AAA" };
  if (ratio >= 4.5) return { grade: "AA", label: "AA" };
  if (ratio >= 3) return { grade: "AA_LARGE", label: "AA Large" };
  return { grade: "FAIL", label: "FAIL" };
}

/**
 * Picks the more readable of black/white text on `backgroundHex`. Used to label palette
 * swatches (the hex code stays legible on light and dark colours alike).
 */
export function readableTextColor(backgroundHex: string): string {
  if (!parseHexColor(backgroundHex)) return "#FFFFFF";
  const onBlack = contrastRatio("#000000", backgroundHex);
  const onWhite = contrastRatio("#FFFFFF", backgroundHex);
  return onBlack >= onWhite ? "#000000" : "#FFFFFF";
}

/**
 * Suggested text/background pair for a palette: the darkest and lightest swatches,
 * ordered so the text sits on the background with the higher contrast of the two
 * directions. Returns null for an empty palette.
 */
export function suggestedTextBackgroundPair(
  palette: readonly string[],
): { text: string; background: string } | null {
  const colors = palette
    .map((c) => normalizeHexColor(c))
    .filter((c): c is string => c !== null);
  if (colors.length === 0) return null;
  let darkest = colors[0];
  let lightest = colors[0];
  for (const color of colors) {
    if (relativeLuminance(color) < relativeLuminance(darkest)) darkest = color;
    if (relativeLuminance(color) > relativeLuminance(lightest)) lightest = color;
  }
  if (darkest === lightest) return { text: darkest, background: lightest };
  const darkOnLight = contrastRatio(darkest, lightest);
  const lightOnDark = contrastRatio(lightest, darkest);
  return darkOnLight >= lightOnDark
    ? { text: darkest, background: lightest }
    : { text: lightest, background: darkest };
}
