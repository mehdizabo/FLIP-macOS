/**
 * Hero Studio panel for FLIP.
 *
 * Hero Studio is the Blender-backed character retarget / batch converter. This
 * view is a self-contained overlay appended to `document.body`: FLIP's wheel
 * (wired elsewhere) calls `openHeroStudio(paths)` with the selected files, and
 * the panel drives the `hero_*` commands through `heroStudioIpc`.
 *
 * All strings live in this module so the panel stays EN/IT without touching the
 * shared i18n catalogue; the active language still comes from FLIP preferences.
 */
import "../styles/hero-studio.css";
import type { UnlistenFn } from "@tauri-apps/api/event";
import {
  buildHeroJob,
  defaultHeroJobSettings,
  HERO_FIRST_MAX,
  HERO_FIRST_MIN,
  HERO_FPS_MAX,
  HERO_FPS_MIN,
  HERO_SCALE_MAX,
  HERO_SCALE_MIN,
  heroCancel,
  heroDirname,
  heroExt,
  heroPickBase,
  heroPickOutput,
  heroRun,
  isHeroFormatAllowed,
  isHeroInputFile,
  normalizeHeroFormat,
  normalizeHeroPath,
  normalizeHeroPaths,
  normalizeHeroPose,
  onHeroProgress,
  toFiniteNumber,
  type HeroFormat,
  type HeroJob,
  type HeroJobError,
  type HeroJobSettings,
  type HeroPose,
  type HeroProgress,
  type HeroRunResult,
} from "../heroStudioIpc";
import { notifyHeroPanel } from "../heroStudioIpc";
import { normalizeLanguage } from "../i18n";
import { basename, escapeHtml, formatError, getPreferences } from "../ipc";
import type { AppLanguage } from "../types";

/** Overlay id; exactly one Hero Studio panel exists at a time. */
export const HERO_STUDIO_OVERLAY_ID = "hero-studio-overlay";

/**
 * Panel sizing contract (mirrored by src/styles/hero-studio.css through the
 * custom properties set on the overlay when it opens).
 */
export const HERO_STUDIO_LAYOUT = {
  maxWidth: 860,
  maxHeight: 760,
  minWidth: 480,
  minHeight: 420,
  compactBreakpoint: 720,
} as const;

// =========================================================================
// Local EN/IT strings
// =========================================================================

const EN_STRINGS = {
  title: "Hero Studio",
  subtitle: "Retarget and convert character animation",
  close: "Close",
  clipsTitle: "Clips",
  filterPlaceholder: "Search clips or folders",
  selectAll: "Select visible",
  selectNone: "Clear selection",
  count: "{selected} of {total} selected",
  noFiles: "No files were passed to Hero Studio.",
  noMatches: "No clips match the search.",
  unsupported: "Not supported by this workflow",
  workflow: "Workflow",
  workflowMotion: "Retarget animation",
  workflowStatic: "Convert static OBJ",
  format: "Output format",
  formatGlb: "Binary glTF (.glb)",
  formatBlend: "Blender (.blend)",
  formatFbx: "FBX (.fbx)",
  formatObj: "OBJ geometry (.obj)",
  character: "Character file",
  characterPlaceholder: "Choose a character rig…",
  output: "Output folder",
  outputPlaceholder: "Choose an output folder…",
  choose: "Choose…",
  advanced: "Advanced options",
  pose: "Character pose",
  poseAuto: "Auto · A / T rest pose",
  poseIdle: "Idle · use rig rest pose",
  poseAlign: "Force joint alignment",
  poseLegacy: "Original Hero bind",
  fps: "FPS",
  first: "Start frame",
  scale: "FBX scale",
  leaf: "Ignore leaf bones",
  motionHint:
    "Character: BLEND, FBX, GLB or glTF. Motion: FBX, GLB or glTF with Mixamo joints.",
  staticHint: "Choose OBJ meshes. OBJ output contains geometry only.",
  presets: "Presets",
  presetDefault: "Default settings",
  presetSave: "Save…",
  presetDelete: "Delete",
  presetNamePlaceholder: "Preset name",
  presetConfirm: "Save preset",
  presetCancel: "Cancel",
  presetExists: "Enter a unique preset name.",
  start: "Convert",
  clipsOne: "1 clip",
  clipsMany: "{count} clips",
  cancel: "Cancel",
  cancelling: "Cancelling…",
  running: "Converting…",
  ready: "Ready.",
  successTitle: "Conversion finished",
  successSummary: "Converted: {succeeded} · Failed: {failed} · Skipped: {skipped}",
  successOutput: "Output: {path}",
  cancelled: "Conversion cancelled.",
  errorPrefix: "Error: {msg}",
  noSelection: "Select at least one clip.",
  needBase: "Choose a character file.",
  needOutput: "Choose an output folder.",
  invalidSettings: "Check FPS, start frame and scale.",
  relativePath: "Some files have no absolute path.",
  invalidFolder: "Choose a valid input folder.",
  badFormat: "Choose a supported output format.",
  unsupportedFile: "Some selected files are not supported.",
} as const;

export type HeroStringKey = keyof typeof EN_STRINGS;

const IT_STRINGS: Record<HeroStringKey, string> = {
  title: "Hero Studio",
  subtitle: "Retarget e conversione dell'animazione dei personaggi",
  close: "Chiudi",
  clipsTitle: "Clip",
  filterPlaceholder: "Cerca clip o cartelle",
  selectAll: "Seleziona visibili",
  selectNone: "Deseleziona",
  count: "{selected} di {total} selezionati",
  noFiles: "Nessun file è stato passato a Hero Studio.",
  noMatches: "Nessuna clip corrisponde alla ricerca.",
  unsupported: "Non supportato da questo flusso",
  workflow: "Flusso",
  workflowMotion: "Retarget animazione",
  workflowStatic: "Converti OBJ statico",
  format: "Formato di output",
  formatGlb: "glTF binario (.glb)",
  formatBlend: "Blender (.blend)",
  formatFbx: "FBX (.fbx)",
  formatObj: "Geometria OBJ (.obj)",
  character: "File personaggio",
  characterPlaceholder: "Scegli un rig del personaggio…",
  output: "Cartella di output",
  outputPlaceholder: "Scegli una cartella di output…",
  choose: "Scegli…",
  advanced: "Opzioni avanzate",
  pose: "Posa del personaggio",
  poseAuto: "Auto · posa A / T",
  poseIdle: "Idle · usa la posa del rig",
  poseAlign: "Forza allineamento articolazioni",
  poseLegacy: "Bind Hero originale",
  fps: "FPS",
  first: "Frame iniziale",
  scale: "Scala FBX",
  leaf: "Ignora ossa foglia",
  motionHint:
    "Personaggio: BLEND, FBX, GLB o glTF. Movimento: FBX, GLB o glTF con giunti Mixamo.",
  staticHint: "Scegli mesh OBJ. L'output OBJ contiene solo geometria.",
  presets: "Preset",
  presetDefault: "Impostazioni predefinite",
  presetSave: "Salva…",
  presetDelete: "Elimina",
  presetNamePlaceholder: "Nome preset",
  presetConfirm: "Salva preset",
  presetCancel: "Annulla",
  presetExists: "Inserisci un nome preset univoco.",
  start: "Converti",
  clipsOne: "1 clip",
  clipsMany: "{count} clip",
  cancel: "Annulla",
  cancelling: "Annullamento…",
  running: "Conversione…",
  ready: "Pronto.",
  successTitle: "Conversione completata",
  successSummary: "Convertiti: {succeeded} · Falliti: {failed} · Saltati: {skipped}",
  successOutput: "Output: {path}",
  cancelled: "Conversione annullata.",
  errorPrefix: "Errore: {msg}",
  noSelection: "Seleziona almeno una clip.",
  needBase: "Scegli un file personaggio.",
  needOutput: "Scegli una cartella di output.",
  invalidSettings: "Controlla FPS, frame iniziale e scala.",
  relativePath: "Alcuni file non hanno un percorso assoluto.",
  invalidFolder: "Scegli una cartella di input valida.",
  badFormat: "Scegli un formato di output supportato.",
  unsupportedFile: "Alcuni file selezionati non sono supportati.",
};

export const HERO_STRINGS: Record<AppLanguage, Record<HeroStringKey, string>> = {
  en: EN_STRINGS,
  it: IT_STRINGS,
};

export function heroString(
  lang: string | null | undefined,
  key: HeroStringKey,
  vars?: Record<string, string | number>,
): string {
  const resolved = normalizeLanguage(lang);
  const template = HERO_STRINGS[resolved][key] ?? EN_STRINGS[key] ?? key;
  if (!vars) return template;
  return template.replace(/\{([a-zA-Z0-9_]+)\}/g, (match, name: string) =>
    Object.prototype.hasOwnProperty.call(vars, name) ? String(vars[name]) : match,
  );
}

// =========================================================================
// Panel model (pure, unit tested)
// =========================================================================

export type HeroStatus =
  | { kind: "idle" }
  | { kind: "error"; message: string }
  | { kind: "success"; result: HeroRunResult }
  | { kind: "cancelled" };

export interface HeroClipEntry {
  path: string;
  name: string;
  folder: string;
  ext: string;
  supported: boolean;
  selected: boolean;
}

export interface HeroModel {
  files: string[];
  selected: Set<string>;
  filter: string;
  settings: HeroJobSettings;
  running: boolean;
  cancelling: boolean;
  progress: HeroProgress | null;
  status: HeroStatus;
}

export interface HeroPreset {
  static: boolean;
  format: HeroFormat;
  pose: HeroPose;
  fps: number;
  first: number;
  scale: number;
  leaf: boolean;
}

/** Fresh panel state. Nothing is selected that the current workflow rejects. */
export function createHeroModel(paths: readonly string[]): HeroModel {
  const files = normalizeHeroPaths(paths);
  const settings = defaultHeroJobSettings();
  return {
    files,
    selected: new Set(files.filter((path) => isHeroInputFile(path, settings.static))),
    filter: "",
    settings,
    running: false,
    cancelling: false,
    progress: null,
    status: { kind: "idle" },
  };
}

export function heroClipEntries(model: HeroModel): HeroClipEntry[] {
  return model.files.map((path) => {
    const normalized = normalizeHeroPath(path);
    return {
      path: normalized,
      name: basename(normalized),
      folder: heroDirname(normalized),
      ext: heroExt(normalized).replace(/^\./, ""),
      supported: isHeroInputFile(normalized, model.settings.static),
      selected: model.selected.has(normalized),
    };
  });
}

export function heroVisibleClips(model: HeroModel): HeroClipEntry[] {
  const needle = model.filter.trim().toLowerCase();
  const clips = heroClipEntries(model);
  if (!needle) return clips;
  return clips.filter((clip) => clip.path.toLowerCase().includes(needle));
}

export function heroSetFilter(model: HeroModel, value: string): void {
  model.filter = value;
}

/** Switching workflow drops selections the new workflow cannot convert. */
export function heroSetWorkflow(model: HeroModel, isStatic: boolean): void {
  model.settings.static = isStatic;
  if (!isStatic && model.settings.format === "obj") {
    model.settings.format = "glb";
  }
  for (const path of [...model.selected]) {
    if (!isHeroInputFile(path, isStatic)) model.selected.delete(path);
  }
}

/** Returns false when the format is unknown or invalid for the workflow. */
export function heroSetFormat(model: HeroModel, raw: unknown): boolean {
  const format = normalizeHeroFormat(raw);
  if (!format || !isHeroFormatAllowed(format, model.settings.static)) return false;
  model.settings.format = format;
  return true;
}

export function heroToggleClip(model: HeroModel, path: string, selected?: boolean): void {
  const normalized = normalizeHeroPath(path);
  if (!model.files.includes(normalized)) return;
  if (!isHeroInputFile(normalized, model.settings.static)) return;
  const next = selected ?? !model.selected.has(normalized);
  if (next) model.selected.add(normalized);
  else model.selected.delete(normalized);
}

export function heroSelectVisible(model: HeroModel, selected: boolean): void {
  for (const clip of heroVisibleClips(model)) {
    if (!clip.supported) continue;
    if (selected) model.selected.add(clip.path);
    else model.selected.delete(clip.path);
  }
}

/** Clears every selection, matching the original "Clear selection" button. */
export function heroClearSelection(model: HeroModel): void {
  model.selected.clear();
}

/** Numeric settings the worker actually consumes for the current workflow. */
export function heroJobSettings(model: HeroModel): HeroJobSettings {
  if (!model.settings.static) return model.settings;
  // The static OBJ workflow ignores import/bake settings; mirror the original
  // host, which always sends 60/1/1 so stale inputs cannot invalidate a run.
  return { ...model.settings, fps: 60, first: 1, scale: 1 };
}

export function heroJobForModel(model: HeroModel): ReturnType<typeof buildHeroJob> {
  return buildHeroJob([...model.selected], heroJobSettings(model));
}

export type HeroStartBlock = HeroJobError | "running";

/** Null means the Convert button may be enabled; nothing ever starts by itself. */
export function heroStartBlockedReason(
  model: HeroModel,
  built: ReturnType<typeof buildHeroJob> = heroJobForModel(model),
): HeroStartBlock | null {
  if (model.running) return "running";
  return built.ok ? null : built.reason;
}

export function heroApplyProgress(model: HeroModel, progress: HeroProgress): void {
  model.progress =
    progress.total > 0
      ? {
          completed: Math.min(progress.completed, progress.total),
          total: progress.total,
          message: progress.message,
        }
      : progress;
}

export function heroApplyResult(model: HeroModel, result: HeroRunResult): void {
  model.status = { kind: "success", result };
  if (model.progress) {
    model.progress = { ...model.progress, completed: model.progress.total };
  }
}

export function heroPresetFromModel(model: HeroModel): HeroPreset {
  const { static: isStatic, format, pose, fps, first, scale, leaf } = model.settings;
  return { static: isStatic, format, pose, fps, first, scale, leaf };
}

function clampNumeric(
  value: unknown,
  min: number,
  max: number,
  fallback: number,
  round: (num: number) => number,
): number {
  const num = toFiniteNumber(value);
  if (num === null) return fallback;
  return Math.min(max, Math.max(min, round(num)));
}

function clampInt(value: unknown, min: number, max: number, fallback: number): number {
  return clampNumeric(value, min, max, fallback, Math.trunc);
}

function clampNumber(value: unknown, min: number, max: number, fallback: number): number {
  return clampNumeric(value, min, max, fallback, (num) => num);
}

/** Clamped pose/numeric fields shared by preset coercion and application. */
function coercePresetFields(
  raw: HeroPreset | Record<string, unknown>,
): Omit<HeroPreset, "static" | "format"> {
  return {
    pose: normalizeHeroPose(raw.pose),
    fps: clampInt(raw.fps, HERO_FPS_MIN, HERO_FPS_MAX, 60),
    first: clampInt(raw.first, HERO_FIRST_MIN, HERO_FIRST_MAX, 1),
    scale: clampNumber(raw.scale, HERO_SCALE_MIN, HERO_SCALE_MAX, 1),
    leaf: raw.leaf === true,
  };
}

/** Validates a persisted preset; unknown shapes are dropped. */
export function coerceHeroPresetValue(raw: unknown): HeroPreset | null {
  if (!raw || typeof raw !== "object") return null;
  const record = raw as Record<string, unknown>;
  const isStatic = record.static === true;
  const format = normalizeHeroFormat(record.format);
  if (!format) return null;
  return {
    static: isStatic,
    format: isHeroFormatAllowed(format, isStatic) ? format : "glb",
    ...coercePresetFields(record),
  };
}

/** Applies a preset without touching the picked character/output paths. */
export function heroApplyPreset(model: HeroModel, preset: HeroPreset): void {
  heroSetWorkflow(model, preset.static);
  heroSetFormat(model, preset.format);
  Object.assign(model.settings, coercePresetFields(preset));
}

export function defaultHeroPreset(): HeroPreset {
  return heroPresetFromModel(createHeroModel([]));
}

// =========================================================================
// DOM panel
// =========================================================================

type HeroAction =
  | "close"
  | "pick-base"
  | "pick-output"
  | "select-all"
  | "select-none"
  | "start"
  | "cancel"
  | "preset-save"
  | "preset-confirm"
  | "preset-cancel"
  | "preset-delete";

const HERO_PRESET_STORAGE_KEY = "flip:heroStudioPresets";
const FOCUSABLE_SELECTOR =
  'button:not([disabled]), input:not([disabled]), select:not([disabled]), summary, [tabindex]:not([tabindex="-1"])';

type PresetStore = Record<string, HeroPreset>;

function loadPresetStore(): PresetStore {
  try {
    if (typeof localStorage === "undefined") return {};
    const raw = localStorage.getItem(HERO_PRESET_STORAGE_KEY);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") return {};
    const store: PresetStore = {};
    for (const [name, value] of Object.entries(parsed as Record<string, unknown>)) {
      const preset = coerceHeroPresetValue(value);
      if (preset && name.trim()) store[name] = preset;
    }
    return store;
  } catch {
    return {};
  }
}

function savePresetStore(store: PresetStore): void {
  try {
    if (typeof localStorage !== "undefined") {
      localStorage.setItem(HERO_PRESET_STORAGE_KEY, JSON.stringify(store));
    }
  } catch {
    // Private mode or quota exceeded: presets simply stay in memory.
  }
}

function detectLanguage(): AppLanguage {
  if (typeof document !== "undefined") {
    const attr = document.documentElement.getAttribute("lang");
    if (attr) return normalizeLanguage(attr);
  }
  if (typeof navigator !== "undefined" && navigator.language) {
    return normalizeLanguage(navigator.language);
  }
  return "en";
}

/**
 * Opens the Hero Studio panel for the given files. The panel is appended to
 * `document.body`, never starts a conversion on its own, and is a no-op outside
 * a DOM (tests, SSR).
 */
export function openHeroStudio(paths: string[]): void {
  if (typeof document === "undefined") return;

  const previousPanel = document.getElementById(HERO_STUDIO_OVERLAY_ID);
  previousPanel?.remove();

  const model = createHeroModel(paths);
  let lang = detectLanguage();
  let presets = loadPresetStore();
  let activePreset = "";
  let presetFormOpen = false;
  let presetError = false;
  let progressUnlisten: UnlistenFn | null = null;

  const previousFocus =
    document.activeElement instanceof HTMLElement ? document.activeElement : null;

  const overlay = document.createElement("div");
  overlay.id = HERO_STUDIO_OVERLAY_ID;
  overlay.className = "hero-studio-overlay";
  overlay.style.setProperty("--hero-panel-max-width", `${HERO_STUDIO_LAYOUT.maxWidth}px`);
  overlay.style.setProperty("--hero-panel-max-height", `${HERO_STUDIO_LAYOUT.maxHeight}px`);
  overlay.style.setProperty("--hero-panel-min-width", `${HERO_STUDIO_LAYOUT.minWidth}px`);
  overlay.style.setProperty("--hero-panel-min-height", `${HERO_STUDIO_LAYOUT.minHeight}px`);

  const s = (key: HeroStringKey, vars?: Record<string, string | number>) =>
    heroString(lang, key, vars);

  const q = <T extends Element>(selector: string): T | null =>
    overlay.querySelector<T>(selector);
  const qa = <T extends Element>(selector: string): T[] =>
    Array.from(overlay.querySelectorAll<T>(selector));

  const clipCount = (count: number): string =>
    count === 1 ? s("clipsOne") : s("clipsMany", { count });

  function jobErrorText(reason: HeroStartBlock): string {
    switch (reason) {
      case "no-files":
        return model.files.length === 0 ? s("noFiles") : s("noSelection");
      case "relative-path":
        return s("relativePath");
      case "unsupported-file":
        return s("unsupportedFile");
      case "no-base":
        return s("needBase");
      case "no-output":
        return s("needOutput");
      case "invalid-folder":
        return s("invalidFolder");
      case "bad-fps":
      case "bad-first":
      case "bad-scale":
        return s("invalidSettings");
      case "bad-format":
        return s("badFormat");
      case "running":
        return s("running");
      default:
        return s("ready");
    }
  }

  function shellHtml(): string {
    return `
      <div class="hero-studio-panel" role="dialog" aria-modal="true" aria-labelledby="hero-studio-title" tabindex="-1">
        <header class="hero-studio-header">
          <div class="hero-studio-heading">
            <h2 class="hero-studio-title" id="hero-studio-title" data-hero-i18n="title">${escapeHtml(s("title"))}</h2>
            <p class="hero-studio-subtitle" data-hero-i18n="subtitle">${escapeHtml(s("subtitle"))}</p>
          </div>
          <button type="button" class="btn btn-sm hero-studio-close" data-hero-action="close" aria-label="${escapeHtml(s("close"))}">✕</button>
        </header>
        <div class="hero-studio-body">
          <section class="hero-studio-clips-pane" aria-labelledby="hero-studio-clips-title">
            <div class="hero-studio-pane-head">
              <h3 class="hero-studio-pane-title" id="hero-studio-clips-title" data-hero-i18n="clipsTitle">${escapeHtml(s("clipsTitle"))}</h3>
              <span class="hero-studio-count" data-hero="count"></span>
            </div>
            <div class="hero-studio-toolbar">
              <input class="mac-input hero-studio-search" type="search" data-hero="filter" data-hero-i18n-placeholder="filterPlaceholder" placeholder="${escapeHtml(s("filterPlaceholder"))}" aria-label="${escapeHtml(s("filterPlaceholder"))}">
              <button type="button" class="btn btn-sm" data-hero-action="select-all" data-hero-i18n="selectAll">${escapeHtml(s("selectAll"))}</button>
              <button type="button" class="btn btn-sm" data-hero-action="select-none" data-hero-i18n="selectNone">${escapeHtml(s("selectNone"))}</button>
            </div>
            <div class="hero-studio-clips" data-hero="clips" role="group" aria-label="${escapeHtml(s("clipsTitle"))}"></div>
            <p class="hero-studio-empty" data-hero="empty" hidden></p>
          </section>
          <aside class="hero-studio-controls">
            <label class="hero-studio-field">
              <span class="hero-studio-field-label" data-hero-i18n="workflow">${escapeHtml(s("workflow"))}</span>
              <select class="mac-select" data-hero="workflow">
                <option value="motion" data-hero-i18n="workflowMotion">${escapeHtml(s("workflowMotion"))}</option>
                <option value="static" data-hero-i18n="workflowStatic">${escapeHtml(s("workflowStatic"))}</option>
              </select>
            </label>
            <label class="hero-studio-field">
              <span class="hero-studio-field-label" data-hero-i18n="format">${escapeHtml(s("format"))}</span>
              <select class="mac-select" data-hero="format">
                <option value="glb" data-hero-i18n="formatGlb">${escapeHtml(s("formatGlb"))}</option>
                <option value="blend" data-hero-i18n="formatBlend">${escapeHtml(s("formatBlend"))}</option>
                <option value="fbx" data-hero-i18n="formatFbx">${escapeHtml(s("formatFbx"))}</option>
                <option value="obj" data-hero-i18n="formatObj">${escapeHtml(s("formatObj"))}</option>
              </select>
            </label>
            <p class="hero-studio-hint" data-hero="hint"></p>
            <div class="hero-studio-picker" data-hero="base-picker">
              <div class="hero-studio-field-label" data-hero-i18n="character">${escapeHtml(s("character"))}</div>
              <div class="hero-studio-path-row">
                <input class="mac-input" data-hero="base" readonly data-hero-i18n-placeholder="characterPlaceholder" placeholder="${escapeHtml(s("characterPlaceholder"))}">
                <button type="button" class="btn btn-sm" data-hero-action="pick-base" data-hero-i18n="choose">${escapeHtml(s("choose"))}</button>
              </div>
            </div>
            <div class="hero-studio-picker">
              <div class="hero-studio-field-label" data-hero-i18n="output">${escapeHtml(s("output"))}</div>
              <div class="hero-studio-path-row">
                <input class="mac-input" data-hero="output" readonly data-hero-i18n-placeholder="outputPlaceholder" placeholder="${escapeHtml(s("outputPlaceholder"))}">
                <button type="button" class="btn btn-sm" data-hero-action="pick-output" data-hero-i18n="choose">${escapeHtml(s("choose"))}</button>
              </div>
            </div>
            <details class="hero-studio-advanced" data-hero="advanced" open>
              <summary data-hero-i18n="advanced">${escapeHtml(s("advanced"))}</summary>
              <label class="hero-studio-field">
                <span class="hero-studio-field-label" data-hero-i18n="pose">${escapeHtml(s("pose"))}</span>
                <select class="mac-select" data-hero="pose">
                  <option value="auto" data-hero-i18n="poseAuto">${escapeHtml(s("poseAuto"))}</option>
                  <option value="idle" data-hero-i18n="poseIdle">${escapeHtml(s("poseIdle"))}</option>
                  <option value="align" data-hero-i18n="poseAlign">${escapeHtml(s("poseAlign"))}</option>
                  <option value="legacy" data-hero-i18n="poseLegacy">${escapeHtml(s("poseLegacy"))}</option>
                </select>
              </label>
              <div class="hero-studio-number-row" data-hero="numeric">
                <label class="hero-studio-field">
                  <span class="hero-studio-field-label" data-hero-i18n="fps">${escapeHtml(s("fps"))}</span>
                  <input class="mac-input" type="number" min="${HERO_FPS_MIN}" max="${HERO_FPS_MAX}" step="1" data-hero="fps">
                </label>
                <label class="hero-studio-field">
                  <span class="hero-studio-field-label" data-hero-i18n="first">${escapeHtml(s("first"))}</span>
                  <input class="mac-input" type="number" min="${HERO_FIRST_MIN}" max="${HERO_FIRST_MAX}" step="1" data-hero="first">
                </label>
                <label class="hero-studio-field">
                  <span class="hero-studio-field-label" data-hero-i18n="scale">${escapeHtml(s("scale"))}</span>
                  <input class="mac-input" type="number" min="${HERO_SCALE_MIN}" max="${HERO_SCALE_MAX}" step="any" data-hero="scale">
                </label>
              </div>
              <label class="hero-studio-check">
                <input type="checkbox" data-hero="leaf">
                <span data-hero-i18n="leaf">${escapeHtml(s("leaf"))}</span>
              </label>
            </details>
            <div class="hero-studio-presets">
              <div class="hero-studio-field-label" data-hero-i18n="presets">${escapeHtml(s("presets"))}</div>
              <div class="hero-studio-path-row">
                <select class="mac-select" data-hero="preset"></select>
                <button type="button" class="btn btn-sm" data-hero-action="preset-save" data-hero-i18n="presetSave">${escapeHtml(s("presetSave"))}</button>
                <button type="button" class="btn btn-sm" data-hero-action="preset-delete" data-hero-i18n="presetDelete">${escapeHtml(s("presetDelete"))}</button>
              </div>
              <div class="hero-studio-path-row" data-hero="preset-form" hidden>
                <input class="mac-input" data-hero="preset-name" maxlength="64" data-hero-i18n-placeholder="presetNamePlaceholder" placeholder="${escapeHtml(s("presetNamePlaceholder"))}">
                <button type="button" class="btn btn-sm btn-primary" data-hero-action="preset-confirm" data-hero-i18n="presetConfirm">${escapeHtml(s("presetConfirm"))}</button>
                <button type="button" class="btn btn-sm" data-hero-action="preset-cancel" data-hero-i18n="presetCancel">${escapeHtml(s("presetCancel"))}</button>
              </div>
              <small class="hero-studio-preset-error" data-hero="preset-error" hidden>${escapeHtml(s("presetExists"))}</small>
            </div>
          </aside>
        </div>
        <footer class="hero-studio-footer">
          <div class="hero-studio-progress" data-hero="progress" role="progressbar" aria-valuemin="0" aria-valuemax="100" hidden>
            <div class="hero-studio-progress-track"><div class="hero-studio-progress-fill" data-hero="progress-fill"></div></div>
            <span class="hero-studio-progress-label" data-hero="progress-label"></span>
          </div>
          <div class="hero-studio-status" data-hero="status" role="status" aria-live="polite"></div>
          <div class="hero-studio-actions">
            <button type="button" class="btn btn-sm" data-hero-action="cancel" data-hero="cancel" hidden>${escapeHtml(s("cancel"))}</button>
            <button type="button" class="btn btn-primary" data-hero-action="start" data-hero="start" disabled>${escapeHtml(s("start"))}</button>
          </div>
        </footer>
      </div>
    `;
  }

  overlay.innerHTML = shellHtml();
  document.body.appendChild(overlay);
  notifyHeroPanel(true);

  const panel = q<HTMLElement>(".hero-studio-panel");

  function localizeStatic(): void {
    qa<HTMLElement>("[data-hero-i18n]").forEach((element) => {
      const key = element.dataset.heroI18n as HeroStringKey | undefined;
      if (key) element.textContent = s(key);
    });
    qa<HTMLInputElement>("[data-hero-i18n-placeholder]").forEach((element) => {
      const key = element.dataset.heroI18nPlaceholder as HeroStringKey | undefined;
      if (key) element.placeholder = s(key);
    });
    q<HTMLButtonElement>('[data-hero-action="close"]')?.setAttribute("aria-label", s("close"));
    q<HTMLElement>(".hero-studio-search")?.setAttribute("aria-label", s("filterPlaceholder"));
    q<HTMLElement>(".hero-studio-clips")?.setAttribute("aria-label", s("clipsTitle"));
  }

  function clipRow(clip: HeroClipEntry): string {
    return `
      <label class="hero-studio-clip${clip.supported ? "" : " is-unsupported"}" title="${escapeHtml(clip.path)}">
        <input type="checkbox" data-hero-clip="${escapeHtml(clip.path)}" ${clip.selected ? "checked" : ""} ${clip.supported && !model.running ? "" : "disabled"}>
        <span class="hero-studio-clip-copy">
          <span class="hero-studio-clip-name">${escapeHtml(clip.name)}</span>
          <span class="hero-studio-clip-folder">${escapeHtml(clip.folder || "/")}</span>
        </span>
        <span class="hero-studio-clip-badge">${escapeHtml(clip.ext)}</span>
        ${clip.supported ? "" : `<span class="hero-studio-clip-warn">${escapeHtml(s("unsupported"))}</span>`}
      </label>
    `;
  }

  function renderClips(): void {
    const list = q<HTMLElement>('[data-hero="clips"]');
    if (!list) return;
    const clips = heroVisibleClips(model);
    list.innerHTML = clips.map(clipRow).join("");
    const empty = q<HTMLElement>('[data-hero="empty"]');
    if (empty) {
      empty.hidden = clips.length > 0;
      empty.textContent = model.files.length === 0 ? s("noFiles") : s("noMatches");
    }
  }

  function renderPresets(): void {
    const select = q<HTMLSelectElement>('[data-hero="preset"]');
    if (select) {
      const names = Object.keys(presets).sort((a, b) => a.localeCompare(b));
      select.innerHTML = [
        `<option value="">${escapeHtml(s("presetDefault"))}</option>`,
        ...names.map((name) => `<option value="${escapeHtml(name)}">${escapeHtml(name)}</option>`),
      ].join("");
      select.value = activePreset;
    }
    const deleteBtn = q<HTMLButtonElement>('[data-hero-action="preset-delete"]');
    if (deleteBtn) deleteBtn.disabled = !activePreset || model.running;
    const form = q<HTMLElement>('[data-hero="preset-form"]');
    if (form) form.hidden = !presetFormOpen;
    const error = q<HTMLElement>('[data-hero="preset-error"]');
    if (error) error.hidden = !presetError;
    const saveBtn = q<HTMLButtonElement>('[data-hero-action="preset-save"]');
    if (saveBtn) saveBtn.disabled = model.running;
  }

  function renderControls(): void {
    const count = q<HTMLElement>('[data-hero="count"]');
    if (count) count.textContent = s("count", { selected: model.selected.size, total: model.files.length });

    const workflow = q<HTMLSelectElement>('[data-hero="workflow"]');
    if (workflow) workflow.value = model.settings.static ? "static" : "motion";

    const format = q<HTMLSelectElement>('[data-hero="format"]');
    if (format) {
      format.value = model.settings.format;
      const objOption = format.querySelector<HTMLOptionElement>('option[value="obj"]');
      if (objOption) objOption.disabled = !model.settings.static;
    }

    const hint = q<HTMLElement>('[data-hero="hint"]');
    if (hint) hint.textContent = model.settings.static ? s("staticHint") : s("motionHint");

    const base = q<HTMLInputElement>('[data-hero="base"]');
    if (base) base.value = model.settings.base;
    const basePicker = q<HTMLElement>('[data-hero="base-picker"]');
    if (basePicker) basePicker.hidden = model.settings.static;

    const output = q<HTMLInputElement>('[data-hero="output"]');
    if (output) output.value = model.settings.output;

    const advanced = q<HTMLElement>('[data-hero="advanced"]');
    if (advanced) advanced.hidden = model.settings.static;

    const setInput = (selector: string, value: string) => {
      const input = q<HTMLInputElement>(selector);
      if (input && document.activeElement !== input) input.value = value;
    };
    setInput('[data-hero="fps"]', String(model.settings.fps));
    setInput('[data-hero="first"]', String(model.settings.first));
    setInput('[data-hero="scale"]', String(model.settings.scale));
    const leaf = q<HTMLInputElement>('[data-hero="leaf"]');
    if (leaf) leaf.checked = model.settings.leaf;
    const pose = q<HTMLSelectElement>('[data-hero="pose"]');
    if (pose) pose.value = model.settings.pose;

    const busyControls: Array<HTMLInputElement | HTMLSelectElement | HTMLButtonElement> = qa(
      '[data-hero="workflow"], [data-hero="format"], [data-hero="pose"], [data-hero="fps"], [data-hero="first"], [data-hero="scale"], [data-hero="leaf"], [data-hero="filter"], [data-hero="preset"], [data-hero-action="select-all"], [data-hero-action="select-none"], [data-hero-action="pick-base"], [data-hero-action="pick-output"], [data-hero-action="close"]',
    );
    for (const control of busyControls) control.disabled = model.running;

    const built = heroJobForModel(model);
    const blocked = heroStartBlockedReason(model, built);
    const start = q<HTMLButtonElement>('[data-hero="start"]');
    if (start) {
      start.disabled = blocked !== null;
      start.textContent = model.running
        ? s("running")
        : built.ok
          ? s("start") + " " + clipCount(built.job.files.length)
          : s("start");
    }

    const cancel = q<HTMLButtonElement>('[data-hero="cancel"]');
    if (cancel) {
      cancel.hidden = !model.running;
      cancel.disabled = model.cancelling;
      cancel.textContent = model.cancelling ? s("cancelling") : s("cancel");
    }

    const progress = q<HTMLElement>('[data-hero="progress"]');
    const fill = q<HTMLElement>('[data-hero="progress-fill"]');
    const label = q<HTMLElement>('[data-hero="progress-label"]');
    if (progress && fill && label) {
      progress.hidden = !model.running;
      const p = model.progress;
      const percent = p && p.total > 0 ? Math.min(100, Math.round((p.completed / p.total) * 100)) : 0;
      fill.style.width = `${percent}%`;
      progress.setAttribute("aria-valuenow", String(percent));
      label.textContent = p
        ? `${p.completed} / ${p.total}${p.message ? ` · ${p.message}` : ""}`
        : "";
    }

    const status = q<HTMLElement>('[data-hero="status"]');
    if (status) {
      let text = "";
      let tone = "";
      if (model.status.kind === "error") {
        text = s("errorPrefix", { msg: model.status.message });
        tone = "is-error";
      } else if (model.status.kind === "success") {
        const result = model.status.result;
        text = [
          s("successTitle"),
          s("successSummary", {
            succeeded: result.succeeded,
            failed: result.failed,
            skipped: result.skipped,
          }),
          ...(result.output ? [s("successOutput", { path: result.output })] : []),
        ].join("\n");
        tone = "is-success";
      } else if (model.status.kind === "cancelled") {
        text = s("cancelled");
      } else if (model.running) {
        text = s("running");
      } else {
        text = blocked !== null ? jobErrorText(blocked) : s("ready");
      }
      status.textContent = text;
      status.className = `hero-studio-status${tone ? ` ${tone}` : ""}`;
    }

    renderPresets();
  }

  function renderAll(): void {
    renderClips();
    renderControls();
  }

  function close(): void {
    if (model.running) return;
    progressUnlisten?.();
    progressUnlisten = null;
    overlay.remove();
    notifyHeroPanel(false);
    // Contract with the wheel: it stays open and inert until the panel is gone.
    if (typeof window !== "undefined" && typeof window.dispatchEvent === "function") {
      window.dispatchEvent(new Event("hero-studio-closed"));
    }
    try {
      previousFocus?.focus();
    } catch {
      // The previously focused element may no longer be in the document.
    }
  }

  async function start(): Promise<void> {
    if (model.running) return;
    const built = heroJobForModel(model);
    if (!built.ok) {
      model.status = { kind: "error", message: jobErrorText(built.reason) };
      renderControls();
      return;
    }
    model.running = true;
    model.cancelling = false;
    model.progress = { completed: 0, total: built.job.files.length, message: "" };
    model.status = { kind: "idle" };
    renderControls();
    try {
      progressUnlisten = await onHeroProgress((progress) => {
        heroApplyProgress(model, progress);
        renderControls();
      });
    } catch {
      progressUnlisten = null;
    }
    try {
      const result = await heroRun(built.job);
      if (model.cancelling) model.status = { kind: "cancelled" };
      else heroApplyResult(model, result);
    } catch (err) {
      model.status = model.cancelling
        ? { kind: "cancelled" }
        : { kind: "error", message: formatError(err) };
    } finally {
      model.running = false;
      model.cancelling = false;
      progressUnlisten?.();
      progressUnlisten = null;
      renderControls();
    }
  }

  async function cancel(): Promise<void> {
    if (!model.running || model.cancelling) return;
    model.cancelling = true;
    renderControls();
    try {
      await heroCancel();
    } catch (err) {
      model.cancelling = false;
      model.status = { kind: "error", message: formatError(err) };
      renderControls();
    }
  }

  async function pick(kind: "base" | "output", button: HTMLButtonElement): Promise<void> {
    if (button.disabled) return;
    button.disabled = true;
    try {
      const value = kind === "base" ? await heroPickBase() : await heroPickOutput();
      if (value) {
        if (kind === "base") model.settings.base = value;
        else model.settings.output = value;
        if (model.status.kind === "error") model.status = { kind: "idle" };
        renderControls();
      }
    } catch (err) {
      model.status = { kind: "error", message: formatError(err) };
      renderControls();
    } finally {
      button.disabled = false;
    }
  }

  function applyPreset(name: string): void {
    const preset = name ? presets[name] : defaultHeroPreset();
    if (!preset) return;
    heroApplyPreset(model, preset);
    activePreset = name && presets[name] ? name : "";
    renderAll();
  }

  function confirmPreset(): void {
    const input = q<HTMLInputElement>('[data-hero="preset-name"]');
    const name = input?.value.trim() ?? "";
    const taken = Object.keys(presets).some(
      (existing) => existing.toLowerCase() === name.toLowerCase(),
    );
    if (!name || name.toLowerCase() === s("presetDefault").toLowerCase() || taken) {
      presetError = true;
      renderPresets();
      input?.focus();
      return;
    }
    presets = { ...presets, [name]: heroPresetFromModel(model) };
    savePresetStore(presets);
    activePreset = name;
    presetFormOpen = false;
    presetError = false;
    if (input) input.value = "";
    renderControls();
  }

  overlay.addEventListener("click", (event) => {
    const target = event.target;
    if (!(target instanceof Element)) return;
    const actionEl = target.closest<HTMLElement>("[data-hero-action]");
    if (!actionEl) {
      if (target === overlay && !model.running) close();
      return;
    }
    const action = actionEl.dataset.heroAction as HeroAction | undefined;
    switch (action) {
      case "close":
        close();
        break;
      case "pick-base":
        void pick("base", actionEl as HTMLButtonElement);
        break;
      case "pick-output":
        void pick("output", actionEl as HTMLButtonElement);
        break;
      case "select-all":
        heroSelectVisible(model, true);
        renderAll();
        break;
      case "select-none":
        heroClearSelection(model);
        renderAll();
        break;
      case "start":
        void start();
        break;
      case "cancel":
        void cancel();
        break;
      case "preset-save":
        presetFormOpen = true;
        presetError = false;
        renderPresets();
        q<HTMLInputElement>('[data-hero="preset-name"]')?.focus();
        break;
      case "preset-confirm":
        confirmPreset();
        break;
      case "preset-cancel":
        presetFormOpen = false;
        presetError = false;
        renderPresets();
        break;
      case "preset-delete":
        if (activePreset && presets[activePreset]) {
          const next = { ...presets };
          delete next[activePreset];
          presets = next;
          savePresetStore(presets);
          activePreset = "";
          renderControls();
        }
        break;
    }
  });

  overlay.addEventListener("change", (event) => {
    const target = event.target;
    if (!(target instanceof HTMLElement)) return;
    if (target instanceof HTMLInputElement && target.dataset.heroClip) {
      heroToggleClip(model, target.dataset.heroClip, target.checked);
      renderControls();
      return;
    }
    switch (target.dataset.hero) {
      case "workflow":
        heroSetWorkflow(model, (target as HTMLSelectElement).value === "static");
        renderAll();
        break;
      case "format":
        heroSetFormat(model, (target as HTMLSelectElement).value);
        renderControls();
        break;
      case "pose":
        model.settings.pose = normalizeHeroPose((target as HTMLSelectElement).value);
        renderControls();
        break;
      case "leaf":
        model.settings.leaf = (target as HTMLInputElement).checked;
        renderControls();
        break;
      case "preset":
        applyPreset((target as HTMLSelectElement).value);
        break;
    }
  });

  overlay.addEventListener("input", (event) => {
    const target = event.target;
    if (!(target instanceof HTMLInputElement)) return;
    const field = target.dataset.hero;
    switch (field) {
      case "filter":
        heroSetFilter(model, target.value);
        renderClips();
        renderControls();
        break;
      case "fps":
      case "first":
      case "scale":
        model.settings[field] = target.value.trim() === "" ? Number.NaN : Number(target.value);
        renderControls();
        break;
    }
  });

  overlay.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      if (!model.running) {
        event.preventDefault();
        close();
      }
      return;
    }
    if (event.key === "Enter" && event.target instanceof HTMLInputElement && event.target.dataset.hero === "preset-name") {
      event.preventDefault();
      confirmPreset();
      return;
    }
    if (event.key !== "Tab") return;
    const focusables = qa<HTMLElement>(FOCUSABLE_SELECTOR).filter(
      (element) => !element.hidden && element.offsetParent !== null,
    );
    if (focusables.length === 0) return;
    const index = focusables.indexOf(document.activeElement as HTMLElement);
    const step = event.shiftKey ? -1 : 1;
    const next = focusables[(index + step + focusables.length) % focusables.length];
    event.preventDefault();
    next.focus();
  });

  localizeStatic();
  renderAll();
  panel?.focus();

  void getPreferences()
    .then((prefs) => {
      const next = normalizeLanguage(prefs.language);
      if (next === lang) return;
      lang = next;
      localizeStatic();
      renderAll();
    })
    .catch(() => {
      // Keep the language detected from the document/navigator.
    });
}

// Referenced for documentation/typing parity with the IPC contract.
export type { HeroJob };
