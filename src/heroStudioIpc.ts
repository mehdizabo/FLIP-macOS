/**
 * Hero Studio: the typed frontend surface for the `hero_*` Tauri commands.
 *
 * Hero Studio is the Blender-backed character retarget / batch converter. This
 * module only forwards the fixed command names to the Rust host; it never
 * spawns Blender on its own. Jobs are validated here before they cross the IPC
 * boundary so a malformed path or setting can never reach the host.
 */
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { basename, isTauriRuntime } from "./ipc";

/** Output formats the Hero worker understands (always lowercase). */
export function notifyHeroPanel(open: boolean): void {
  if (isTauriRuntime()) {
    void invoke("hero_set_panel_open", { open }).catch(() => undefined);
  }
}

export const HERO_FORMATS = ["glb", "blend", "fbx", "obj"] as const;
export type HeroFormat = (typeof HERO_FORMATS)[number];

/** Character rest-pose strategies exposed by the Hero worker. */
export const HERO_POSES = ["auto", "idle", "align", "legacy"] as const;
export type HeroPose = (typeof HERO_POSES)[number];

/** Motion inputs accepted for retargeting. */
export const HERO_MOTION_INPUT_EXTS = [".fbx", ".glb", ".gltf"] as const;
/** Static inputs accepted by the OBJ workflow. */
export const HERO_STATIC_INPUT_EXTS = [".obj"] as const;
/** Character files accepted by the base/character picker. */
export const HERO_BASE_EXTS = [".blend", ".fbx", ".glb", ".gltf"] as const;

/** Numeric bounds mirrored from the original Hero Studio host. */
export const HERO_FPS_MIN = 1;
export const HERO_FPS_MAX = 240;
export const HERO_FIRST_MIN = 0;
export const HERO_FIRST_MAX = 10000;
export const HERO_SCALE_MIN = 0.001;
export const HERO_SCALE_MAX = 1000;

/** Shown when a conversion is requested outside the desktop runtime. */
export const HERO_PREVIEW_UNAVAILABLE =
  "Hero Studio conversion is only available in the FLIP desktop app.";

/** Settings collected by the panel for one `hero_run` job. */
export interface HeroJobSettings {
  base: string;
  output: string;
  fps: number;
  first: number;
  scale: number;
  leaf: boolean;
  pose: HeroPose;
  format: HeroFormat;
  static: boolean;
}

/** The exact payload nested under `job` for `hero_run`. */
export interface HeroJob {
  base: string;
  input: string;
  output: string;
  files: string[];
  fps: number;
  first: number;
  scale: number;
  leaf: boolean;
  static: boolean;
  pose: string;
  format: string;
}

/** Result returned by `hero_run`. */
export interface HeroRunResult {
  succeeded: number;
  failed: number;
  skipped: number;
  output: string;
}

/** Payload of the `hero-progress` event. */
export interface HeroProgress {
  completed: number;
  total: number;
  message: string;
}

/** Why a job cannot be built; the view maps each code to a localized message. */
export type HeroJobError =
  | "no-files"
  | "relative-path"
  | "unsupported-file"
  | "no-base"
  | "no-output"
  | "invalid-folder"
  | "bad-fps"
  | "bad-first"
  | "bad-scale"
  | "bad-format";

export type HeroJobBuild = { ok: true; job: HeroJob } | { ok: false; reason: HeroJobError };

export function defaultHeroJobSettings(): HeroJobSettings {
  return {
    base: "",
    output: "",
    fps: 60,
    first: 1,
    scale: 1,
    leaf: false,
    pose: "auto",
    format: "glb",
    static: false,
  };
}

/** Normalizes a POSIX-ish path: collapses separators, resolves `.` and `..`. */
export function normalizeHeroPath(raw: string): string {
  const trimmed = typeof raw === "string" ? raw.trim() : "";
  if (!trimmed) return "";
  const unified = trimmed.replace(/\\/g, "/");
  const absolute = unified.startsWith("/");
  const parts: string[] = [];
  for (const part of unified.split("/")) {
    if (!part || part === ".") continue;
    if (part === "..") {
      if (parts.length > 0 && parts[parts.length - 1] !== "..") parts.pop();
      else if (!absolute) parts.push("..");
      continue;
    }
    parts.push(part);
  }
  const joined = parts.join("/");
  if (absolute) return `/${joined}`;
  return joined;
}

/** Trims, normalizes and de-duplicates paths while preserving their order. */
export function normalizeHeroPaths(paths: readonly string[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const raw of paths) {
    const path = normalizeHeroPath(raw);
    if (!path || seen.has(path)) continue;
    seen.add(path);
    out.push(path);
  }
  return out;
}

export function isAbsoluteHeroPath(path: string): boolean {
  return normalizeHeroPath(path).startsWith("/");
}

/** Lowercase extension including the dot, or "" when there is none. */
export function heroExt(path: string): string {
  const name = basename(normalizeHeroPath(path));
  const dot = name.lastIndexOf(".");
  if (dot <= 0 || dot === name.length - 1) return "";
  return name.slice(dot).toLowerCase();
}

export function heroInputExts(isStatic: boolean): readonly string[] {
  return isStatic ? HERO_STATIC_INPUT_EXTS : HERO_MOTION_INPUT_EXTS;
}

/** True for an absolute input file accepted by the given workflow. */
export function isHeroInputFile(path: string, isStatic: boolean): boolean {
  if (!isAbsoluteHeroPath(path)) return false;
  return heroInputExts(isStatic).includes(heroExt(path));
}

/** True for an absolute character/base file accepted by the worker. */
export function isHeroBaseFile(path: string): boolean {
  if (!isAbsoluteHeroPath(path)) return false;
  return (HERO_BASE_EXTS as readonly string[]).includes(heroExt(path));
}

/** The matching member of a closed string list, or null. */
function asMember<T extends string>(list: readonly T[], value: string): T | null {
  return (list as readonly string[]).includes(value) ? (value as T) : null;
}

export function normalizeHeroFormat(raw: unknown): HeroFormat | null {
  if (typeof raw !== "string") return null;
  return asMember(HERO_FORMATS, raw.trim().toLowerCase().replace(/^\./, ""));
}

export function normalizeHeroPose(raw: unknown): HeroPose {
  return (typeof raw === "string" ? asMember(HERO_POSES, raw) : null) ?? "auto";
}

/** OBJ output is geometry-only, so it is offered by the static workflow only. */
export function isHeroFormatAllowed(format: HeroFormat, isStatic: boolean): boolean {
  return format !== "obj" || isStatic;
}

/** Directory containing a normalized absolute file path. */
export function heroDirname(path: string): string {
  const normalized = normalizeHeroPath(path);
  if (!normalized) return "";
  if (!normalized.startsWith("/")) {
    const idx = normalized.lastIndexOf("/");
    return idx > 0 ? normalized.slice(0, idx) : "";
  }
  const idx = normalized.lastIndexOf("/");
  return idx <= 0 ? "/" : normalized.slice(0, idx);
}

/** True when any path is not absolute (all callers pass normalized paths). */
function hasRelativePath(paths: readonly string[]): boolean {
  return paths.some((path) => !path.startsWith("/"));
}

/**
 * Deepest directory shared by every file, i.e. the `input` folder sent to the
 * worker. Returns "" when any path is relative or the list is empty.
 */
export function commonParent(paths: readonly string[]): string {
  const normalized = normalizeHeroPaths(paths);
  if (normalized.length === 0) return "";
  if (hasRelativePath(normalized)) return "";

  const directories = normalized.map((path) => heroDirname(path));
  const split = directories.map((dir) => (dir === "/" ? [] : dir.slice(1).split("/")));
  const common = [...split[0]];
  for (const segments of split.slice(1)) {
    let index = 0;
    while (index < common.length && index < segments.length && common[index] === segments[index]) {
      index += 1;
    }
    common.length = index;
  }
  return common.length === 0 ? "/" : `/${common.join("/")}`;
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

/**
 * Lenient numeric coercion for settings and counter payloads: numbers and
 * numeric strings become a finite number, everything else null.
 */
export function toFiniteNumber(value: unknown): number | null {
  const num = typeof value === "number" ? value : Number(value);
  return Number.isFinite(num) ? num : null;
}

/**
 * Validates settings and builds the exact `hero_run` job. `files` must be
 * absolute; `input` is derived as their common parent so the UI never guesses.
 */
export function buildHeroJob(
  files: readonly string[],
  settings: HeroJobSettings,
): HeroJobBuild {
  const normalized = normalizeHeroPaths(files);
  if (normalized.length === 0) return { ok: false, reason: "no-files" };
  if (hasRelativePath(normalized)) {
    return { ok: false, reason: "relative-path" };
  }
  if (normalized.some((path) => !isHeroInputFile(path, settings.static))) {
    return { ok: false, reason: "unsupported-file" };
  }

  const base = normalizeHeroPath(settings.base);
  if (base) {
    if (!base.startsWith("/")) return { ok: false, reason: "relative-path" };
    if (!isHeroBaseFile(base)) return { ok: false, reason: "no-base" };
  } else if (!settings.static) {
    return { ok: false, reason: "no-base" };
  }

  const output = normalizeHeroPath(settings.output);
  if (!output) return { ok: false, reason: "no-output" };
  if (!output.startsWith("/")) return { ok: false, reason: "relative-path" };
  if (output === "/") return { ok: false, reason: "invalid-folder" };

  if (!Number.isInteger(settings.fps) || settings.fps < HERO_FPS_MIN || settings.fps > HERO_FPS_MAX) {
    return { ok: false, reason: "bad-fps" };
  }
  if (
    !Number.isInteger(settings.first) ||
    settings.first < HERO_FIRST_MIN ||
    settings.first > HERO_FIRST_MAX
  ) {
    return { ok: false, reason: "bad-first" };
  }
  if (
    !isFiniteNumber(settings.scale) ||
    settings.scale < HERO_SCALE_MIN ||
    settings.scale > HERO_SCALE_MAX
  ) {
    return { ok: false, reason: "bad-scale" };
  }

  const format = normalizeHeroFormat(settings.format);
  if (!format || !isHeroFormatAllowed(format, settings.static)) {
    return { ok: false, reason: "bad-format" };
  }

  const input = commonParent(normalized);
  if (!input || input === "/") return { ok: false, reason: "invalid-folder" };

  return {
    ok: true,
    job: {
      base,
      input,
      output,
      files: normalized,
      fps: settings.fps,
      first: settings.first,
      scale: settings.scale,
      leaf: Boolean(settings.leaf),
      static: Boolean(settings.static),
      pose: normalizeHeroPose(settings.pose),
      format,
    },
  };
}

/** Coerces a native picker payload to an absolute path or null. */
export function coercePickedPath(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  const path = normalizeHeroPath(raw);
  return path && path.startsWith("/") ? path : null;
}

/** Coerces a `hero_run` payload, defaulting every count to a safe zero. */
export function coerceHeroRunResult(raw: unknown): HeroRunResult {
  const record = raw && typeof raw === "object" ? (raw as Record<string, unknown>) : {};
  const count = (value: unknown): number => {
    const num = toFiniteNumber(value);
    return num === null ? 0 : Math.max(0, Math.trunc(num));
  };
  return {
    succeeded: count(record.succeeded),
    failed: count(record.failed),
    skipped: count(record.skipped),
    output: typeof record.output === "string" ? record.output : "",
  };
}

/** Coerces a `hero-progress` payload; malformed payloads are ignored. */
export function coerceHeroProgress(raw: unknown): HeroProgress | null {
  if (!raw || typeof raw !== "object") return null;
  const record = raw as Record<string, unknown>;
  const total = Number(record.total);
  if (!Number.isFinite(total) || total < 0) return null;
  const completedRaw = Number(record.completed);
  const completed = Number.isFinite(completedRaw)
    ? Math.min(Math.max(0, Math.trunc(completedRaw)), Math.trunc(total))
    : 0;
  return {
    completed,
    total: Math.trunc(total),
    message: typeof record.message === "string" ? record.message : "",
  };
}

/** Opens the character/base picker. Resolves null when the user cancels. */
export async function heroPickBase(): Promise<string | null> {
  if (!isTauriRuntime()) return null;
  return coercePickedPath(await invoke<unknown>("hero_pick_base"));
}

/** Opens the output-folder picker. Resolves null when the user cancels. */
export async function heroPickOutput(): Promise<string | null> {
  if (!isTauriRuntime()) return null;
  return coercePickedPath(await invoke<unknown>("hero_pick_output"));
}

/** Starts one conversion job. The job must already be validated by buildHeroJob. */
export async function heroRun(job: HeroJob): Promise<HeroRunResult> {
  if (!isTauriRuntime()) {
    throw new Error(HERO_PREVIEW_UNAVAILABLE);
  }
  return coerceHeroRunResult(await invoke<unknown>("hero_run", { job }));
}

/** Asks the host to stop the running job. */
export async function heroCancel(): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke<void>("hero_cancel");
}

type ListenFn = <T>(
  event: string,
  handler: (event: { payload: T }) => void,
) => Promise<UnlistenFn>;

/**
 * Subscribes to `hero-progress`. Exposed with an injectable listener so the
 * payload coercion can be tested without a real Tauri event bus.
 */
export async function subscribeHeroProgress(
  callback: (progress: HeroProgress) => void,
  listenFn: ListenFn = listen as unknown as ListenFn,
): Promise<UnlistenFn> {
  return listenFn<unknown>("hero-progress", (event) => {
    const progress = coerceHeroProgress(event.payload);
    if (progress) callback(progress);
  });
}

/** Subscribes to conversion progress; a no-op outside the desktop runtime. */
export async function onHeroProgress(
  callback: (progress: HeroProgress) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) return () => {};
  return subscribeHeroProgress(callback);
}
