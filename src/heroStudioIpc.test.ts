import { describe, expect, test } from "bun:test";
import {
  buildHeroJob,
  commonParent,
  coerceHeroProgress,
  coerceHeroRunResult,
  coercePickedPath,
  defaultHeroJobSettings,
  heroCancel,
  heroExt,
  heroInputExts,
  heroPickBase,
  heroPickOutput,
  heroRun,
  HERO_PREVIEW_UNAVAILABLE,
  isHeroBaseFile,
  isHeroFormatAllowed,
  isHeroInputFile,
  normalizeHeroFormat,
  normalizeHeroPath,
  normalizeHeroPaths,
  normalizeHeroPose,
  onHeroProgress,
  subscribeHeroProgress,
  type HeroFormat,
  type HeroJob,
} from "./heroStudioIpc";

interface InvokeCall {
  cmd: string;
  args?: Record<string, unknown>;
}

interface Harness {
  calls: InvokeCall[];
  restore: () => void;
}

/**
 * Mirrors src/ipc.test.ts / meshStudioIpc.test.ts: @tauri-apps/api's isTauri()
 * reads globalThis.isTauri and invoke() goes through window.__TAURI_INTERNALS__.
 */
function useRuntime(
  isTauri: boolean,
  handler: (cmd: string, args?: Record<string, unknown>) => unknown = () => null,
): Harness {
  const g = globalThis as Record<string, unknown>;
  const prevWindow = g.window;
  const prevIsTauri = g.isTauri;
  const calls: InvokeCall[] = [];
  g.window = isTauri
    ? {
        __TAURI_INTERNALS__: {
          invoke: async (cmd: string, args?: Record<string, unknown>) => {
            calls.push({ cmd, args });
            return handler(cmd, args);
          },
        },
      }
    : { location: { hash: "#wheel" } };
  if (isTauri) g.isTauri = true;
  else delete g.isTauri;
  return {
    calls,
    restore: () => {
      g.window = prevWindow;
      if (prevIsTauri === undefined) delete g.isTauri;
      else g.isTauri = prevIsTauri;
    },
  };
}

const motionJob: HeroJob = {
  base: "/work/rig/hero.blend",
  input: "/work/clips",
  output: "/work/out",
  files: ["/work/clips/a.fbx"],
  fps: 60,
  first: 1,
  scale: 1,
  leaf: false,
  static: false,
  pose: "auto",
  format: "glb",
};

describe("Hero Studio IPC in the browser-preview mock mode", () => {
  test("never fabricates a pick, a conversion or a cancel", async () => {
    const h = useRuntime(false);
    try {
      expect(await heroPickBase()).toBeNull();
      expect(await heroPickOutput()).toBeNull();
      await heroCancel();

      let caught: unknown = null;
      try {
        await heroRun(motionJob);
      } catch (err) {
        caught = err;
      }
      expect(caught instanceof Error).toBe(true);
      expect(caught instanceof Error ? caught.message : "").toBe(HERO_PREVIEW_UNAVAILABLE);

      const unlisten = await onHeroProgress(() => {});
      expect(typeof unlisten).toBe("function");
      unlisten();
      expect(h.calls).toEqual([]);
    } finally {
      h.restore();
    }
  });
});

describe("Hero Studio IPC in the Tauri runtime", () => {
  test("pick commands forward the fixed names with no arguments", async () => {
    const h = useRuntime(true, (cmd) => (cmd === "hero_pick_base" ? "/work/rig/hero.blend" : "/work/out"));
    try {
      expect(await heroPickBase()).toBe("/work/rig/hero.blend");
      expect(await heroPickOutput()).toBe("/work/out");
      expect(h.calls).toEqual([
        { cmd: "hero_pick_base", args: {} },
        { cmd: "hero_pick_output", args: {} },
      ]);
    } finally {
      h.restore();
    }
  });

  test("pick results are coerced to an absolute path or null", async () => {
    const h = useRuntime(true, () => 42);
    try {
      expect(await heroPickBase()).toBeNull();
    } finally {
      h.restore();
    }
    const h2 = useRuntime(true, () => "   ");
    try {
      expect(await heroPickOutput()).toBeNull();
    } finally {
      h2.restore();
    }
  });

  test("heroRun forwards the job under the job argument and coerces the result", async () => {
    const h = useRuntime(true, () => ({
      succeeded: "2",
      failed: 1,
      skipped: -3,
      output: "/work/out",
    }));
    try {
      const result = await heroRun(motionJob);
      expect(h.calls).toEqual([{ cmd: "hero_run", args: { job: motionJob } }]);
      expect(result).toEqual({
        succeeded: 2,
        failed: 1,
        skipped: 0,
        output: "/work/out",
      });
    } finally {
      h.restore();
    }
  });

  test("heroCancel forwards the fixed name with no arguments", async () => {
    const h = useRuntime(true);
    try {
      await heroCancel();
      expect(h.calls).toEqual([{ cmd: "hero_cancel", args: {} }]);
    } finally {
      h.restore();
    }
  });

  test("subscribeHeroProgress listens to hero-progress and drops malformed payloads", async () => {
    const events: string[] = [];
    const delivered: Array<{ completed: number; total: number; message: string }> = [];
    const unlisten = await subscribeHeroProgress(
      (progress) => delivered.push(progress),
      (event, handler) => {
        events.push(event);
        (handler as (e: { payload: unknown }) => void)({ payload: { completed: 2, total: 5, message: "baking" } });
        (handler as (e: { payload: unknown }) => void)({ payload: { completed: 1 } });
        (handler as (e: { payload: unknown }) => void)({ payload: "nope" });
        return Promise.resolve(() => {});
      },
    );
    expect(events).toEqual(["hero-progress"]);
    expect(delivered).toEqual([{ completed: 2, total: 5, message: "baking" }]);
    expect(typeof unlisten).toBe("function");
  });
});

describe("Hero path helpers", () => {
  test("normalizeHeroPath collapses separators and resolves dot segments", () => {
    expect(normalizeHeroPath("  /work//clips/./sub/../a.fbx  ")).toBe("/work/clips/a.fbx");
    expect(normalizeHeroPath("relative/a//b")).toBe("relative/a/b");
    expect(normalizeHeroPath("../x")).toBe("../x");
    expect(normalizeHeroPath("")).toBe("");
    expect(normalizeHeroPath("/")).toBe("/");
  });

  test("normalizeHeroPaths trims, normalizes and de-duplicates in order", () => {
    expect(
      normalizeHeroPaths([" /a/b.fbx ", "/a/b.fbx", "/a//c.glb", "", "/a/./c.glb"]),
    ).toEqual(["/a/b.fbx", "/a/c.glb"]);
  });

  test("commonParent returns the deepest shared directory", () => {
    expect(commonParent(["/work/clips/a.fbx"])).toBe("/work/clips");
    expect(
      commonParent(["/work/clips/a.fbx", "/work/clips/sub/b.glb"]),
    ).toBe("/work/clips");
    expect(commonParent(["/work/a.fbx", "/other/b.fbx"])).toBe("/");
    expect(commonParent(["/work/a.fbx", "relative/b.fbx"])).toBe("");
    expect(commonParent([])).toBe("");
    expect(commonParent(["/work/clips/"])).toBe("/work");
    expect(commonParent(["/a.fbx", "/b.fbx"])).toBe("/");
  });

  test("extensions and accept lists follow the workflow", () => {
    expect(heroExt("/a/B.FBX")).toBe(".fbx");
    expect(heroExt("/a/noext")).toBe("");
    expect(heroInputExts(false)).toEqual([".fbx", ".glb", ".gltf"]);
    expect(heroInputExts(true)).toEqual([".obj"]);
    expect(isHeroInputFile("/a/x.fbx", false)).toBe(true);
    expect(isHeroInputFile("/a/x.obj", false)).toBe(false);
    expect(isHeroInputFile("/a/x.obj", true)).toBe(true);
    expect(isHeroInputFile("a/x.fbx", false)).toBe(false);
    expect(isHeroBaseFile("/rig/hero.blend")).toBe(true);
    expect(isHeroBaseFile("/rig/hero.obj")).toBe(false);
  });
});

describe("Hero format and pose guards", () => {
  test("normalizeHeroFormat accepts the four worker formats, lowercase", () => {
    expect(normalizeHeroFormat("GLB")).toBe("glb");
    expect(normalizeHeroFormat(".FBX")).toBe("fbx");
    expect(normalizeHeroFormat(" blend ")).toBe("blend");
    expect(normalizeHeroFormat("obj")).toBe("obj");
    expect(normalizeHeroFormat("gltf")).toBeNull();
    expect(normalizeHeroFormat(7)).toBeNull();
  });

  test("OBJ output is static-only and poses fall back to auto", () => {
    expect(isHeroFormatAllowed("obj", true)).toBe(true);
    expect(isHeroFormatAllowed("obj", false)).toBe(false);
    expect(isHeroFormatAllowed("glb", false)).toBe(true);
    expect(normalizeHeroPose("idle")).toBe("idle");
    expect(normalizeHeroPose("bogus")).toBe("auto");
    expect(normalizeHeroPose(undefined)).toBe("auto");
  });
});

describe("buildHeroJob", () => {
  const settings = {
    ...defaultHeroJobSettings(),
    base: "/work/rig/hero.blend",
    output: "/work/out",
  };

  test("builds the exact hero_run job with absolute files and a common parent input", () => {
    const built = buildHeroJob(
      ["/work/clips/a.fbx", "/work/clips/sub/b.glb", "/work/clips/a.fbx"],
      { ...settings, format: "GLB" as unknown as HeroFormat },
    );
    expect(built.ok).toBe(true);
    if (!built.ok) return;
    expect(built.job).toEqual({
      base: "/work/rig/hero.blend",
      input: "/work/clips",
      output: "/work/out",
      files: ["/work/clips/a.fbx", "/work/clips/sub/b.glb"],
      fps: 60,
      first: 1,
      scale: 1,
      leaf: false,
      static: false,
      pose: "auto",
      format: "glb",
    });
  });

  test("the static workflow accepts OBJ files and does not require a character", () => {
    const built = buildHeroJob(["/work/meshes/a.obj"], {
      ...defaultHeroJobSettings(),
      base: "",
      output: "/work/out",
      static: true,
      format: "obj",
    });
    expect(built.ok).toBe(true);
    if (built.ok) expect(built.job.format).toBe("obj");
  });

  test("rejects every invalid setting with a specific reason", () => {
    const reason = (files: string[], override: Partial<Parameters<typeof buildHeroJob>[1]>) => {
      const built = buildHeroJob(files, { ...settings, ...override });
      return built.ok ? "ok" : built.reason;
    };
    expect(reason([], {})).toBe("no-files");
    expect(reason(["relative/a.fbx"], {})).toBe("relative-path");
    expect(reason(["/a/a.obj"], {})).toBe("unsupported-file");
    expect(reason(["/a/a.fbx"], { base: "" })).toBe("no-base");
    expect(reason(["/a/a.fbx"], { base: "/rig/hero.obj" })).toBe("no-base");
    expect(reason(["/a/a.fbx"], { base: "rig/hero.blend" })).toBe("relative-path");
    expect(reason(["/a/a.fbx"], { output: "" })).toBe("no-output");
    expect(reason(["/a/a.fbx"], { output: "out" })).toBe("relative-path");
    expect(reason(["/a/a.fbx"], { output: "/" })).toBe("invalid-folder");
    expect(reason(["/a/a.fbx"], { fps: 0 })).toBe("bad-fps");
    expect(reason(["/a/a.fbx"], { fps: 241 })).toBe("bad-fps");
    expect(reason(["/a/a.fbx"], { fps: 1.5 })).toBe("bad-fps");
    expect(reason(["/a/a.fbx"], { first: -1 })).toBe("bad-first");
    expect(reason(["/a/a.fbx"], { first: 10001 })).toBe("bad-first");
    expect(reason(["/a/a.fbx"], { scale: 0 })).toBe("bad-scale");
    expect(reason(["/a/a.fbx"], { scale: 1001 })).toBe("bad-scale");
    expect(reason(["/a/a.fbx"], { format: "obj" })).toBe("bad-format");
    expect(reason(["/a/a.fbx"], { format: "gltf" as never })).toBe("bad-format");
    expect(reason(["/a.fbx", "/b.fbx"], {})).toBe("invalid-folder");
  });
});

describe("Hero payload coercion", () => {
  test("coercePickedPath keeps only absolute strings", () => {
    expect(coercePickedPath("/a/b.blend")).toBe("/a/b.blend");
    expect(coercePickedPath(" relative/b ")).toBeNull();
    expect(coercePickedPath("")).toBeNull();
    expect(coercePickedPath(null)).toBeNull();
    expect(coercePickedPath(3)).toBeNull();
  });

  test("coerceHeroRunResult defaults counts safely", () => {
    expect(coerceHeroRunResult({ succeeded: 2, failed: 1, skipped: 0, output: "/o" })).toEqual({
      succeeded: 2,
      failed: 1,
      skipped: 0,
      output: "/o",
    });
    expect(coerceHeroRunResult(null)).toEqual({
      succeeded: 0,
      failed: 0,
      skipped: 0,
      output: "",
    });
    expect(coerceHeroRunResult({ succeeded: -2, failed: "x", skipped: 1.9 }).skipped).toBe(1);
  });

  test("coerceHeroProgress clamps and ignores malformed payloads", () => {
    expect(coerceHeroProgress({ completed: 2, total: 5, message: "baking" })).toEqual({
      completed: 2,
      total: 5,
      message: "baking",
    });
    expect(coerceHeroProgress({ completed: 9, total: 5 })).toEqual({
      completed: 5,
      total: 5,
      message: "",
    });
    expect(coerceHeroProgress({ completed: -1, total: 5 })?.completed).toBe(0);
    expect(coerceHeroProgress({ completed: 1 })).toBeNull();
    expect(coerceHeroProgress({ total: -1 })).toBeNull();
    expect(coerceHeroProgress("nope")).toBeNull();
  });
});
