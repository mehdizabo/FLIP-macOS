import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import {
  createHeroModel,
  defaultHeroPreset,
  HERO_STUDIO_LAYOUT,
  HERO_STUDIO_OVERLAY_ID,
  HERO_STRINGS,
  heroApplyPreset,
  heroApplyProgress,
  heroApplyResult,
  heroClipEntries,
  heroJobForModel,
  heroJobSettings,
  heroPresetFromModel,
  heroClearSelection,
  heroSelectVisible,
  heroSetFilter,
  heroSetFormat,
  heroSetWorkflow,
  heroStartBlockedReason,
  heroString,
  heroToggleClip,
  heroVisibleClips,
  coerceHeroPresetValue,
  openHeroStudio,
} from "./HeroStudio";

describe("Hero Studio local strings", () => {
  test("EN and IT expose the same non-empty keys", () => {
    const enKeys = Object.keys(HERO_STRINGS.en).sort();
    const itKeys = Object.keys(HERO_STRINGS.it).sort();
    expect(itKeys).toEqual(enKeys);
    for (const key of enKeys) {
      expect(HERO_STRINGS.en[key as keyof typeof HERO_STRINGS.en].trim().length).toBeGreaterThan(0);
      expect(HERO_STRINGS.it[key as keyof typeof HERO_STRINGS.it].trim().length).toBeGreaterThan(0);
    }
  });

  test("interpolates variables, keeps unknown placeholders and falls back to EN", () => {
    expect(heroString("en", "clipsMany", { count: 3 })).toBe("3 clips");
    expect(heroString("en", "clipsMany", {})).toBe("{count} clips");
    expect(heroString("it", "start")).toBe("Converti");
    expect(heroString("fr", "title")).toBe("Hero Studio");
  });
});

describe("Hero Studio panel model", () => {
  test("normalizes files, de-duplicates and selects only supported motion clips", () => {
    const model = createHeroModel([" /in/a.fbx ", "/in/a.fbx", "relative/b.fbx", "/in/c.obj"]);
    expect(model.files).toEqual(["/in/a.fbx", "relative/b.fbx", "/in/c.obj"]);
    expect([...model.selected]).toEqual(["/in/a.fbx"]);
    expect(model.running).toBe(false);
    expect(model.status).toEqual({ kind: "idle" });
    expect(heroClipEntries(model)[0]).toEqual({
      path: "/in/a.fbx",
      name: "a.fbx",
      folder: "/in",
      ext: "fbx",
      supported: true,
      selected: true,
    });
  });

  test("switching workflow drops unsupported selections and keeps OBJ static-only", () => {
    const model = createHeroModel(["/in/a.fbx", "/in/b.obj"]);
    heroSetWorkflow(model, true);
    expect([...model.selected]).toEqual([]);
    heroToggleClip(model, "/in/b.obj", true);
    expect([...model.selected]).toEqual(["/in/b.obj"]);
    expect(heroSetFormat(model, "obj")).toBe(true);

    heroSetWorkflow(model, false);
    expect(model.settings.format).toBe("glb");
    expect([...model.selected]).toEqual([]);
    expect(heroSetFormat(model, "obj")).toBe(false);
    expect(heroSetFormat(model, "nope")).toBe(false);
  });

  test("search filters the list and select-all/none only touch visible supported clips", () => {
    const model = createHeroModel(["/in/hero/a.fbx", "/in/other/b.fbx", "/in/hero/c.obj"]);
    heroSetFilter(model, "HERO");
    expect(heroVisibleClips(model).map((clip) => clip.path)).toEqual([
      "/in/hero/a.fbx",
      "/in/hero/c.obj",
    ]);
    heroClearSelection(model);
    expect(model.selected.size).toBe(0);
    heroSelectVisible(model, true);
    expect([...model.selected]).toEqual(["/in/hero/a.fbx"]);
  });

  test("a job needs explicit picks and is never started automatically", () => {
    const model = createHeroModel(["/in/a/x.fbx", "/in/a/y.fbx"]);
    expect(heroStartBlockedReason(model)).toBe("no-base");
    model.settings.base = "/rig/hero.blend";
    expect(heroStartBlockedReason(model)).toBe("no-output");
    model.settings.output = "/out";
    expect(heroStartBlockedReason(model)).toBeNull();

    const built = heroJobForModel(model);
    expect(built.ok).toBe(true);
    if (built.ok) {
      expect(built.job.input).toBe("/in/a");
      expect(built.job.files).toEqual(["/in/a/x.fbx", "/in/a/y.fbx"]);
      expect(built.job.format).toBe("glb");
    }
    // Building a job is pure: the model is still idle and nothing ran.
    expect(model.running).toBe(false);
    expect(model.status).toEqual({ kind: "idle" });
  });

  test("the static workflow always sends the numeric defaults the worker ignores", () => {
    const model = createHeroModel(["/in/a.obj"]);
    heroSetWorkflow(model, true);
    model.settings.fps = Number.NaN;
    model.settings.first = -5;
    model.settings.scale = 0;
    const effective = heroJobSettings(model);
    expect(effective.fps).toBe(60);
    expect(effective.first).toBe(1);
    expect(effective.scale).toBe(1);
  });

  test("progress is clamped and results close out the progress bar", () => {
    const model = createHeroModel([]);
    heroApplyProgress(model, { completed: 3, total: 5, message: "baking" });
    expect(model.progress).toEqual({ completed: 3, total: 5, message: "baking" });
    heroApplyProgress(model, { completed: 9, total: 5, message: "" });
    expect(model.progress?.completed).toBe(5);

    heroApplyResult(model, { succeeded: 2, failed: 0, skipped: 1, output: "/out" });
    expect(model.status.kind).toBe("success");
    expect(model.progress?.completed).toBe(5);
  });

  test("presets round-trip settings and coerce hostile stored values", () => {
    const model = createHeroModel(["/in/a.fbx"]);
    heroSetWorkflow(model, true);
    heroSetFormat(model, "obj");
    model.settings.pose = "align";
    model.settings.fps = 24;
    model.settings.first = 0;
    model.settings.scale = 2;
    model.settings.leaf = true;

    const preset = heroPresetFromModel(model);
    const target = createHeroModel(["/in/b.obj"]);
    heroApplyPreset(target, preset);
    expect(heroPresetFromModel(target)).toEqual(preset);

    expect(defaultHeroPreset()).toEqual({
      static: false,
      format: "glb",
      pose: "auto",
      fps: 60,
      first: 1,
      scale: 1,
      leaf: false,
    });
    expect(coerceHeroPresetValue(preset)).toEqual(preset);
    const coerced = coerceHeroPresetValue({ ...preset, fps: 999, scale: 0 });
    expect(coerced?.fps).toBe(240);
    expect(coerced?.scale).toBe(0.001);
    expect(coerceHeroPresetValue({ format: "nope" })).toBeNull();
    expect(coerceHeroPresetValue("nope")).toBeNull();
  });
});

describe("Hero Studio layout contract", () => {
  test("panel dimensions stay in sync with the stylesheet", () => {
    expect(HERO_STUDIO_LAYOUT).toEqual({
      maxWidth: 860,
      maxHeight: 760,
      minWidth: 480,
      minHeight: 420,
      compactBreakpoint: 720,
    });
    const css = readFileSync(new URL("../styles/hero-studio.css", import.meta.url).pathname, "utf8");
    for (const token of [
      "--hero-panel-max-width",
      "--hero-panel-max-height",
      "--hero-panel-min-width",
      "--hero-panel-min-height",
      `max-width: ${HERO_STUDIO_LAYOUT.compactBreakpoint}px`,
    ]) {
      expect(css).toContain(token);
    }
  });

  test("opening outside a DOM is a safe no-op", () => {
    expect(HERO_STUDIO_OVERLAY_ID).toBe("hero-studio-overlay");
    expect(openHeroStudio(["/in/a.fbx"])).toBe(undefined);
  });
});
