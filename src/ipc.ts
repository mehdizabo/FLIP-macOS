import { invoke, isTauri } from "@tauri-apps/api/core";
import { emit, listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { normalizeLanguage } from "./i18n";
import { APP_VERSION } from "./version";
import {
  isImageToolToken,
  toolActionsForExtensions,
  toolOutputExtension,
  toolOutputSuffix,
} from "./imageTools";
import type {
  AppPreferences,
  ConversionCompletePayload,
  ConversionProgressPayload,
  ConversionResult,
  CreateNewResult,
  DetectedTools,
  EngineStatus,
  FeedbackKind,
  FileGroup,
  FormatFamily,
  HapticIntensity,
  InspectFilesResult,
  NewFileKindInfo,
  NewFileKindsResponse,
  PermissionRequestKind,
  PermissionsStatus,
  HyprlandSetupStatus,
  QuickActionsStatus,
  RecentConversion,
  RuntimePlatform,
  SettingsNavigatePayload,
  ThumbnailResult,
  UpdateCheckResult,
  UserTemplateInfo,
  WheelDragFilesPayload,
  WheelMode,
  WheelPointerMovePayload,
  WheelPointerReleasePayload,
  AudioPeaksResult,
  WheelStatePayload,
} from "./types";

export const MOCK_PREFS_STORAGE_KEY = "flip:mockPreferences";
export const BATCH_HANDOFF_STORAGE_KEY = "flip:batchPendingFiles";
export const BATCH_RESULTS_STORAGE_KEY = "flip:batchLastResults";

export function isTauriRuntime(): boolean {
  try {
    return isTauri();
  } catch {
    return false;
  }
}

export function detectRuntimePlatform(
  status?: Pick<EngineStatus, "platform"> | null,
): RuntimePlatform {
  if (status?.platform === "linux" || status?.platform === "macos") {
    return status.platform;
  }
  if (typeof navigator !== "undefined") {
    const ua = `${navigator.userAgent ?? ""} ${navigator.platform ?? ""}`;
    if (/\bLinux\b/i.test(ua)) {
      return "linux";
    }
    // Tauri's Linux WebView (WebKitGTK) may report an empty or generic platform
    // string; the UA still carries the engine/app hints AppWebKitGTK/Tauri, so
    // treat those spellings as Linux too. "macos" stays the default outside
    // Tauri (existing tests/preview rely on it) — no plugin-os dependency is
    // added (package.json only ships @tauri-apps/api).
    if (/\b(WebKitGTK|Tauri)\b/i.test(ua)) {
      return "linux";
    }
  }
  return "macos";
}

/**
 * Async platform detection via the `app_platform` Tauri command (registered in `lib.rs`,
 * implemented in `host/commands.rs`). Falls back to UA/engine detection outside Tauri.
 * The resolved value is cached so repeated callers stay synchronous-cheap after first call.
 */
let cachedAppPlatform: RuntimePlatform | null = null;

export async function appPlatform(): Promise<RuntimePlatform> {
  if (cachedAppPlatform) return cachedAppPlatform;
  if (isTauriRuntime()) {
    try {
      const raw = await invoke<string>("app_platform");
      if (raw === "linux" || raw === "macos") {
        cachedAppPlatform = raw;
        applyRuntimePlatformAttribute(raw);
        return raw;
      }
    } catch {
      // fall through to heuristic detection
    }
  }
  cachedAppPlatform = detectRuntimePlatform();
  applyRuntimePlatformAttribute(cachedAppPlatform);
  return cachedAppPlatform;
}

export function applyRuntimePlatformAttribute(
  platform?: RuntimePlatform,
): RuntimePlatform {
  // Synchronous UA detect first: on a real Linux WebView this is "linux" from
  // the first paint, so the Linux-solid CSS applies without waiting for the
  // async getEngineStatus()/app_platform round-trip. Once an attribute is set,
  // a later heuristic "macos" must never downgrade a confirmed "linux" (one
  // render can only learn more, never less); an explicit argument, however,
  // is authoritative — engine status is the ground truth (see callers in
  // Views' refreshPerms, which pass detectRuntimePlatform(engines)).
  const detected = detectRuntimePlatform();
  const current =
    typeof document !== "undefined" && document.documentElement
      ? document.documentElement.dataset.platform
      : undefined;
  const resolved =
    platform ??
    (current === "linux" || detected === "linux" ? "linux" : detected);
  if (typeof document !== "undefined" && document.documentElement) {
    document.documentElement.dataset.platform = resolved;
  }
  return resolved;
}

export function escapeHtml(raw: string): string {
  return raw
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

export function basename(filePath: string): string {
  const cleaned = filePath.replace(/\/+$/, "");
  const idx = cleaned.lastIndexOf("/");
  if (idx >= 0) return cleaned.slice(idx + 1) || cleaned;
  const winIdx = cleaned.lastIndexOf("\\");
  return winIdx >= 0 ? cleaned.slice(winIdx + 1) || cleaned : cleaned;
}

export function dirname(filePath: string): string {
  const cleaned = filePath.replace(/\/+$/, "");
  const idx = cleaned.lastIndexOf("/");
  if (idx > 0) return cleaned.slice(0, idx);
  return "/";
}

export function extLower(filePath: string): string {
  const name = basename(filePath);
  const dot = name.lastIndexOf(".");
  if (dot <= 0 || dot === name.length - 1) return "";
  return name.slice(dot + 1).toLowerCase();
}

export function formatError(err: unknown): string {
  if (err instanceof Error) return err.message;
  if (typeof err === "string") return err;
  try {
    return JSON.stringify(err);
  } catch {
    return "Unexpected error";
  }
}

export function normalizeHapticIntensity(raw?: string | null): HapticIntensity {
  const cleaned = typeof raw === "string" ? raw.trim().toLowerCase() : "";
  switch (cleaned) {
    case "light":
    case "1":
    case "subtle":
      return "light";
    case "medium":
    case "2":
      return "medium";
    case "firm":
    case "3":
    case "default":
      return "firm";
    case "strong":
    case "4":
    case "5":
    case "max":
      return "strong";
    default:
      return "firm";
  }
}

export function defaultPreferences(): AppPreferences {
  return {
    version: 1,
    soundEnabled: true,
    hapticsEnabled: true,
    hapticIntensity: "firm",
    auraEnabled: true,
    notificationsEnabled: true,
    dragTrigger: "Down",
    idleShortcut: "Option+Shift+Space",
    mouseTriggerButton: null,
    autoRenameOnCreate: true,
    openAfterCreating: false,
    launchAtLogin: false,
    outputSubfolder: null,
    fallbackFolder: null,
    imageQuality: 92,
    preserveExif: true,
    stripGpsExif: false,
    pdfDpi: 144,
    pdfPageSize: "a4",
    ffmpegPath: null,
    pandocPath: null,
    preferredFormats: {
      image: ["PNG", "JPG", "WEBP", "HEIC", "PDF", "REMOVE_BG", "TIFF", "GIF", "BMP", "ICO", "ICNS", "TXT"],
      pdf: [
        "PNG",
        "JPG",
        "TXT",
        "DOCX",
        "OPTIMIZE_PDF",
        "STRIP_METADATA",
        "PDFA",
        "MD",
        "HTML",
        "RTF",
        "WEBP",
        "HEIC",
        "TIFF",
        "ODT",
        "EPUB",
        "FB2",
        "RST",
      ],
      document: [
        "PDF",
        "DOCX",
        "MD",
        "HTML",
        "TXT",
        "RTF",
        "ODT",
        "PNG",
        "JPG",
        "WEBP",
        "HEIC",
        "EPUB",
        "FB2",
        "RST",
      ],
      data: ["JSON", "YAML", "TOML", "CSV", "XLSX", "XML", "MD", "HTML", "PDF", "TXT"],
      audio: ["MP3", "M4A", "WAV", "TRANSCRIBE", "FLAC", "AIFF", "ALAC", "CAF", "OGG", "OPUS", "AAC"],
      video: ["MP4", "MOV", "GIF", "TRANSCRIBE", "M4A", "MP3", "WAV", "MKV", "WEBM", "AVI", "M4V"],
    },
    newFileVisibleKinds: ["folder", "txt", "md", "rtf", "docx", "xlsx", "html", "clipboard"],
    recentConversions: [],
    onboardingCompleted: false,
    language: "en",
    watchFolders: [],
    recipes: [],
    holdToOpenEnabled: false,
    holdToOpenMs: 3000,
  };
}

// ---------- Browser Preview Mock State ----------

const MOCK_BUILT_IN_KINDS: NewFileKindInfo[] = [
  { id: "folder", name: "Folder", extension: null, category: "system", page: 1, available: true, disabledReason: null },
  { id: "txt", name: "Plain Text", extension: "txt", category: "document", page: 1, available: true, disabledReason: null },
  { id: "md", name: "Markdown", extension: "md", category: "document", page: 1, available: true, disabledReason: null },
  { id: "rtf", name: "Rich Text", extension: "rtf", category: "document", page: 1, available: true, disabledReason: null },
  { id: "docx", name: "Word Document", extension: "docx", category: "office", page: 1, available: true, disabledReason: null },
  { id: "xlsx", name: "Spreadsheet", extension: "xlsx", category: "office", page: 1, available: true, disabledReason: null },
  { id: "html", name: "HTML", extension: "html", category: "code", page: 1, available: true, disabledReason: null },
  { id: "clipboard", name: "From Clipboard", extension: "png", category: "clipboard", page: 1, available: true, disabledReason: null },
  { id: "json", name: "JSON", extension: "json", category: "data", page: 2, available: true, disabledReason: null },
  { id: "csv", name: "CSV", extension: "csv", category: "data", page: 2, available: true, disabledReason: null },
  { id: "yaml", name: "YAML Config", extension: "yaml", category: "data", page: 2, available: true, disabledReason: null },
  { id: "toml", name: "TOML Config", extension: "toml", category: "data", page: 2, available: true, disabledReason: null },
  { id: "xml", name: "XML Document", extension: "xml", category: "data", page: 2, available: true, disabledReason: null },
  { id: "pdf", name: "Blank PDF (A4)", extension: "pdf", category: "document", page: 2, available: true, disabledReason: null },
  { id: "sh", name: "Shell Script", extension: "sh", category: "code", page: 2, available: true, disabledReason: null },
  { id: "py", name: "Python", extension: "py", category: "code", page: 2, available: true, disabledReason: null },
  { id: "swift", name: "Swift", extension: "swift", category: "code", page: 2, available: true, disabledReason: null },
  { id: "pptx", name: "Presentation", extension: "pptx", category: "office", page: 2, available: true, disabledReason: null },
  { id: "pages", name: "Pages Document", extension: "pages", category: "iwork", page: 2, available: true, disabledReason: null },
  { id: "numbers", name: "Numbers Sheet", extension: "numbers", category: "iwork", page: 2, available: true, disabledReason: null },
  { id: "keynote", name: "Keynote Deck", extension: "key", category: "iwork", page: 2, available: false, disabledReason: "Keynote.app not installed" },
];

const MOCK_TEMPLATES: UserTemplateInfo[] = [
  {
    id: "template:/Users/demo/Library/Application Support/FLIP/Templates/Meeting Notes.md",
    name: "Meeting Notes",
    group: null,
    extension: "md",
    sourcePath: "/Users/demo/Library/Application Support/FLIP/Templates/Meeting Notes.md",
  },
];

const mockEventListeners = new Map<string, Set<(payload: unknown) => void>>();

function emitMockEvent<T>(eventName: string, payload: T): void {
  const listeners = mockEventListeners.get(eventName);
  if (!listeners) return;
  for (const fn of listeners) {
    fn(payload);
  }
}

function loadMockPrefs(): AppPreferences {
  try {
    const raw = localStorage.getItem(MOCK_PREFS_STORAGE_KEY);
    if (raw) {
      return { ...defaultPreferences(), ...JSON.parse(raw) };
    }
  } catch {
    // ignore storage errors
  }
  const seeded = defaultPreferences();
  seeded.recentConversions = [
    {
      sourceName: "IMG_4820.heic",
      targetFormat: "PNG",
      outputPath: "/Users/demo/Desktop/IMG_4820.png",
      timestampUtc: new Date(Date.now() - 12 * 60_000).toISOString(),
    },
    {
      sourceName: "Quarterly-Report.pdf",
      targetFormat: "MD",
      outputPath: "/Users/demo/Documents/Quarterly-Report.md",
      timestampUtc: new Date(Date.now() - 48 * 60_000).toISOString(),
    },
  ];
  return seeded;
}

function saveMockPrefs(prefs: AppPreferences): void {
  try {
    localStorage.setItem(MOCK_PREFS_STORAGE_KEY, JSON.stringify(prefs));
  } catch {
    // ignore
  }
}

const IMAGE_EXTS = new Set(["png", "jpg", "jpeg", "webp", "bmp", "tif", "tiff", "gif", "heic", "heif", "avif", "icns", "ico", "svg"]);
const MESH_EXTS = new Set(["stl", "obj", "ply", "glb", "gltf", "3mf", "dae", "fbx"]);
const VECTOR_EXTS = new Set(["dxf"]);

let mockWheelState: WheelStatePayload = {
  mode: "convert",
  files: ["/Users/demo/Desktop/vacation-photo.heic"],
  isDrag: false,
  targetFolder: "/Users/demo/Desktop",
  compatibleFormats: ["PNG", "JPG", "WEBP", "PDF", "REMOVE_BG", "TIFF", "GIF", "BMP", "ZIP"],
  batchActions: [],
  toolActions: toolActionsForExtensions(["heic"], IMAGE_EXTS),
  groups: [
    {
      family: "image",
      label: "Images",
      extensions: ["heic"],
      count: 1,
      targets: ["PNG", "JPG", "WEBP", "HEIC", "PDF", "REMOVE_BG", "TIFF", "GIF", "BMP", "ICO", "ICNS", "TXT"],
    },
  ],
  originX: 220,
  originY: 220,
  family: "image",
  imageWidth: 4032,
  imageHeight: 3024,
};

let mockPermissions: PermissionsStatus = {
  accessibility: true,
  automationFinder: "granted",
  inputMonitoring: true,
};

let mockQuickActions: QuickActionsStatus = {
  servicesDir: "/Users/demo/Library/Services",
  convertInstalled: false,
  newFileInstalled: false,
  convertPath: "/Users/demo/Library/Services/Convert with FLIP.workflow",
  newFilePath: "/Users/demo/Library/Services/New File with FLIP.workflow",
  cliExecutable: "/Applications/FLIP.app/Contents/MacOS/flip",
  cliSymlinkPath: null,
};

let mockCancelRequested = false;

const DATA_EXTS = new Set([
  "json", "yaml", "yml", "toml", "xml", "csv", "xlsx", "tsv", "jsonl", "ini",
  "xlsm", "xltx", "ods", "xls",
]);
export const AUDIO_NATIVE_EXTS = new Set(["wav", "aiff", "aif", "m4a", "aac", "alac", "caf", "flac", "mp3"]);
const AUDIO_EXTS = new Set([
  "mp3", "wav", "flac", "ogg", "m4a", "aac", "wma", "opus", "aiff", "aif", "alac", "caf",
  "ac3", "eac3", "dts", "ape", "wv", "mp2", "amr", "au", "voc", "mka", "ra",
]);
const VIDEO_EXTS = new Set([
  "mp4", "mkv", "webm", "avi", "mov", "wmv", "m4v", "3gp", "3g2", "ts", "m2ts", "mts", "flv",
  "f4v", "asf", "vob", "rm", "rmvb", "ogv", "m2v", "divx", "xvid", "hevc", "mpeg", "mpg",
]);
const SUBTITLE_EXTS = new Set(["srt", "vtt", "ass", "ssa"]);
const EXTENDED_AUDIO_TARGETS = ["AC3", "EAC3", "WV", "MP2", "AU", "VOC", "MKA", "DTS", "RA", "WMA"];
const EXTENDED_VIDEO_TARGETS = [
  "3GP", "TS", "M2TS", "FLV", "F4V", "ASF", "VOB", "WMV", "OGV", "RM", "HEVC", "MPEG", "MPG",
  "DIVX", "XVID", "RMVB", "MD",
];
const SUBTITLE_TARGETS = ["SRT", "VTT", "ASS"];
const ARCHIVE_EXTS = new Set(["zip", "tar", "gz", "tgz", "7z", "rar", "cbz"]);
const ARCHIVE_TARGETS = ["ZIP", "TAR", "TGZ", "GZ", "7Z"];
export const DOC_NATIVE_EXTS = new Set([
  "txt",
  "md",
  "markdown",
  "html",
  "htm",
  "docx",
  "odt",
  "rtf",
  "doc",
  "epub",
  "fb2",
  "rst",
]);
export const DOC_PANDOC_ONLY_EXTS = new Set(["tex", "typ", "adoc", "org", "ipynb", "pptx"]);

// Every extension the mock policy knows as a *file*; a lone trailing-dotted name outside
// this set is treated as a folder (the mock cannot stat the real filesystem).
export const KNOWN_FILE_EXTS = new Set([
  ...IMAGE_EXTS,
  ...DATA_EXTS,
  ...AUDIO_EXTS,
  ...VIDEO_EXTS,
  ...ARCHIVE_EXTS,
  ...MESH_EXTS,
  ...VECTOR_EXTS,
  ...DOC_NATIVE_EXTS,
  ...DOC_PANDOC_ONLY_EXTS,
  "pdf",
  "pages",
  "numbers",
  "key",
  "gpx",
  "kml",
  "geojson",
  "srt",
  "vtt",
  "ass",
  "ssa",
]);

function canonicalForExt(ext: string): string {
  switch (ext) {
    case "jpeg":
      return "JPG";
    case "tif":
      return "TIFF";
    case "markdown":
      return "MD";
    case "htm":
      return "HTML";
    case "yml":
      return "YAML";
    case "heif":
      return "HEIC";
    case "aif":
      return "AIFF";
    default:
      return ext.toUpperCase();
  }
}

function mockTargetsForExt(
  ext: string,
  caps: { pandoc?: boolean; ffmpeg?: boolean; whisper?: boolean } = {},
): { targets: string[]; family: FormatFamily | null } {
  const hasFfmpeg = caps.ffmpeg ?? true;
  const hasWhisper = caps.whisper ?? true;
  const hasPandoc = caps.pandoc ?? false;
  if (IMAGE_EXTS.has(ext)) {
    return {
      targets: ["PNG", "JPG", "WEBP", "HEIC", "PDF", "REMOVE_BG", "TIFF", "GIF", "BMP", "ICO", "ICNS", "TXT", ...(ext === "svg" ? ["DXF"] : [])],
      family: "image",
    };
  }
  if (MESH_EXTS.has(ext)) {
    const meshTargets = ["STL", "OBJ", "PLY", "GLB", "GLTF", "3MF", "DAE", "FBX"].filter((t) => t.toLowerCase() !== ext);
    return { targets: [...meshTargets, "PNG", "JPG", "WEBP", "BMP", "PDF", "GIF", "SVG", "DXF"], family: "mesh" };
  }
  if (VECTOR_EXTS.has(ext)) {
    return { targets: ["SVG", "PNG", "JPG", "WEBP", "BMP", "PDF"], family: "vector" };
  }
  if (ARCHIVE_EXTS.has(ext)) {
    return { targets: ["UNZIP", ...ARCHIVE_TARGETS], family: "archive" };
  }
  if (DATA_EXTS.has(ext)) {
    return {
      targets: [
        "JSON", "JSONL", "YAML", "TOML", "XML", "CSV", "TSV", "INI", "XLSX", "TXT", "HTML", "MD", "PDF",
      ],
      family: "data",
    };
  }
  if (AUDIO_EXTS.has(ext)) {
    if (hasFfmpeg) {
      return {
        targets: [
          "MP3", "M4A", "WAV", "FLAC", "AIFF", "ALAC", "CAF", "OGG", "OPUS", "AAC",
          ...EXTENDED_AUDIO_TARGETS,
          "MD",
          ...(hasWhisper ? ["TRANSCRIBE", "SRT", "VTT"] : []),
        ],
        family: "audio",
      };
    }
    if (AUDIO_NATIVE_EXTS.has(ext)) {
      return {
        targets: [
          "M4A", "WAV", "FLAC", "AIFF", "ALAC", "CAF",
          ...(hasWhisper ? ["TRANSCRIBE", "SRT", "VTT"] : []),
        ],
        family: "audio",
      };
    }
    return { targets: [], family: "audio" };
  }
  if (VIDEO_EXTS.has(ext)) {
    if (hasFfmpeg) {
      return {
        targets: [
          "MP4", "MOV", "GIF", "M4A", "MP3", "WAV", "MKV", "WEBM", "AVI", "M4V",
          ...(hasWhisper ? ["TRANSCRIBE"] : []),
          ...EXTENDED_VIDEO_TARGETS,
          "FLAC", "OGG", "OPUS", "AAC", "AIFF", "ALAC", "CAF",
          ...EXTENDED_AUDIO_TARGETS,
          ...SUBTITLE_TARGETS,
        ],
        family: "video",
      };
    }
    if (ext === "mp4" || ext === "mov" || ext === "m4v") {
      return { targets: ["MP4", "MOV", "M4V", "M4A", "WAV", "GIF"], family: "video" };
    }
    return { targets: [], family: "video" };
  }
  if (SUBTITLE_EXTS.has(ext)) {
    return { targets: hasFfmpeg ? [...SUBTITLE_TARGETS] : [], family: "document" };
  }
  if (ext === "pdf") {
    const targets = [
      "PNG",
      "JPG",
      "WEBP",
      "HEIC",
      "TIFF",
      "OPTIMIZE_PDF",
      "STRIP_METADATA",
      "PDFA",
      "TXT",
      "DOCX",
      "MD",
      "HTML",
      "RTF",
      "ODT",
      "EPUB",
      "FB2",
      "RST",
    ];
    return { targets, family: "pdf" };
  }
  if (DOC_NATIVE_EXTS.has(ext)) {
    const targets = [
      "PDF",
      "DOCX",
      "MD",
      "HTML",
      "TXT",
      "RTF",
      "ODT",
      "PNG",
      "JPG",
      "WEBP",
      "HEIC",
      "EPUB",
      "FB2",
      "RST",
    ];
    if (hasPandoc) {
      targets.push("ADOC", "IPYNB", "ORG", "TEX", "TYP", "PPTX");
    }
    return { targets, family: "document" };
  }
  if (DOC_PANDOC_ONLY_EXTS.has(ext)) {
    const targets = hasPandoc
      ? [
          "PDF", "DOCX", "MD", "HTML", "TXT", "RTF", "ODT", "PNG", "JPG", "WEBP", "HEIC", "EPUB", "FB2",
          "RST", "ADOC", "IPYNB", "ORG", "TEX", "TYP", "PPTX",
        ]
      : [];
    return { targets, family: "document" };
  }
  if (ext === "pages") return { targets: ["PDF", "DOCX", "RTF", "TXT", "EPUB"], family: "iwork" };
  if (ext === "numbers") return { targets: ["PDF", "XLSX", "CSV"], family: "iwork" };
  if (ext === "key") return { targets: ["PDF", "PPTX"], family: "iwork" };
  return { targets: [], family: null };
}

export function inspectFilesLocally(
  paths: string[],
  caps: { pandoc?: boolean; ffmpeg?: boolean; whisper?: boolean } = {},
): InspectFilesResult {
  if (paths.length === 0 || paths.length > 128) {
    return {
      files: paths,
      compatibleFormats: [],
      batchActions: [],
      toolActions: [],
      groups: [],
      availabilityMessage: paths.length === 0 ? "Drop local files here" : "Select between 1 and 128 files.",
      lastSuccessfulTarget: null,
      engineAdvice: [],
      family: null,
      imageWidth: null,
      imageHeight: null,
    };
  }

  // A lone folder-shaped path archives as ZIP next to the folder (same rule as the
  // Rust policy: a folder extension like `.pages` stays an iWork package, not a folder).
  // The mock cannot stat the filesystem, so "folder-shaped" means: extension-less, or a
  // trailing slash, or a dotted name that is not a known file extension.
  const IWORK_EXTS = new Set(["pages", "numbers", "key"]);
  const isFolderPath = (p: string): boolean => {
    const ext = extLower(p);
    if (IWORK_EXTS.has(ext)) return false;
    if (ext === "" || p.endsWith("/")) return true;
    return !KNOWN_FILE_EXTS.has(ext);
  };
  if (paths.length === 1 && isFolderPath(paths[0] ?? "")) {
    return {
      files: paths,
      compatibleFormats: ["ZIP"],
      batchActions: ["ZIP"],
      toolActions: [],
      availabilityMessage: "",
      lastSuccessfulTarget: null,
      engineAdvice: [],
      family: null,
      imageWidth: null,
      imageHeight: null,
    };
  }

  let shared: string[] | null = null;
  let primaryFamily: FormatFamily | null = null;

  for (const p of paths) {
    const ext = extLower(p);
    const same = canonicalForExt(ext);
    const { targets, family } = mockTargetsForExt(ext, caps);
    if (primaryFamily === null) primaryFamily = family;
    const filtered = targets.filter((t) => t !== same && (paths.length === 1 || t !== "UNZIP"));
    if (shared === null) {
      shared = filtered;
    } else {
      const nextSet = new Set(filtered);
      shared = shared.filter((f) => nextSet.has(f));
    }
  }

  const exts = paths.map(extLower);
  const compatibleFormats = shared ?? [];
  if (paths.length === 1 && !ARCHIVE_EXTS.has(exts[0] ?? "") && !compatibleFormats.includes("ZIP")) {
    compatibleFormats.push("ZIP");
  }

  const batchActions: string[] = [];
  if (paths.length >= 2) {
    if (exts.every((e) => IMAGE_EXTS.has(e))) batchActions.push("COMBINE_PDF", "ANIMATE_GIF");
    else if (exts.every((e) => e === "pdf")) batchActions.push("MERGE_PDF");
    batchActions.push("ZIP");
  }

  const availabilityMessage =
    compatibleFormats.length === 0 && batchActions.length === 0
      ? `${paths.length === 1 ? "1 file selected" : `${paths.length} files selected`}\nNo common output format`
      : "";

  // "Group by type": one bucket per family present, each with the targets `outputs()`
  // would offer for just that bucket (a lone non-archive file also gains ZIP).
  const groupLabel = (family: FormatFamily | null): string => {
    switch (family) {
      case "image":
        return "Images";
      case "pdf":
        return "PDF";
      case "document":
        return "Documents";
      case "data":
        return "Data";
      case "audio":
        return "Audio";
      case "video":
        return "Video";
      case "iwork":
        return "iWork";
      case "archive":
        return "Archives";
      default:
        return "Other";
    }
  };
  const buckets = new Map<string, { family: FormatFamily | null; members: string[] }>();
  for (const p of paths) {
    const { family } = mockTargetsForExt(extLower(p), caps);
    const key = family ?? "__other__";
    const bucket = buckets.get(key) ?? { family, members: [] };
    bucket.members.push(p);
    buckets.set(key, bucket);
  }
  const groups: FileGroup[] = Array.from(buckets.values()).map(({ family, members }) => {
    let targets: string[] | null = null;
    const memberExts: string[] = [];
    for (const member of members) {
      const ext = extLower(member);
      if (ext && !memberExts.includes(ext)) memberExts.push(ext);
      const same = canonicalForExt(ext);
      const filtered = mockTargetsForExt(ext, caps).targets.filter(
        (tg) => tg !== same && (members.length === 1 || tg !== "UNZIP"),
      );
      targets = targets === null ? filtered : targets.filter((tg) => filtered.includes(tg));
    }
    const groupTargets = targets ?? [];
    if (
      members.length === 1 &&
      !ARCHIVE_EXTS.has(extLower(members[0] ?? "")) &&
      !groupTargets.includes("ZIP")
    ) {
      groupTargets.push("ZIP");
    }
    memberExts.sort();
    return {
      family,
      label: groupLabel(family),
      extensions: memberExts,
      count: members.length,
      targets: groupTargets,
    };
  });

  return {
    files: paths,
    compatibleFormats,
    batchActions,
    toolActions: toolActionsForExtensions(exts, IMAGE_EXTS),
    groups,
    availabilityMessage,
    lastSuccessfulTarget: null,
    engineAdvice: [],
    family: primaryFamily,
    imageWidth: primaryFamily === "image" ? 4032 : null,
    imageHeight: primaryFamily === "image" ? 3024 : null,
  };
}

function makeDemoThumbnailSvg(ext: string): string {
  const upper = (ext || "FILE")
    .replace(/[^\x20-\x7E]/g, "")
    .toUpperCase()
    .slice(0, 5) || "FILE";
  const svgStr = `<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 128 128">
    <defs>
      <linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
        <stop offset="0%" stop-color="#38bdf8"/>
        <stop offset="100%" stop-color="#6366f1"/>
      </linearGradient>
    </defs>
    <rect x="16" y="10" width="96" height="108" rx="16" fill="url(#g)"/>
    <rect x="24" y="20" width="80" height="58" rx="10" fill="rgba(255,255,255,0.22)"/>
    <text x="64" y="102" font-family="-apple-system,sans-serif" font-size="18" font-weight="700" fill="#ffffff" text-anchor="middle">${upper}</text>
  </svg>`;
  return btoa(svgStr);
}

// ---------- Public Typed IPC Surface ----------

export async function getWheelState(): Promise<WheelStatePayload> {
  if (!isTauriRuntime()) {
    const hashQuery = window.location.hash.split("?")[1] ?? "";
    const params = new URLSearchParams(hashQuery);
    const demo = params.get("demo");
    if (demo === "image") {
      const files = ["/Users/demo/Desktop/vacation-photo.heic"];
      const inspected = inspectFilesLocally(files);
      mockWheelState = {
        ...mockWheelState,
        mode: "convert",
        files,
        compatibleFormats: inspected.compatibleFormats,
        batchActions: inspected.batchActions,
        toolActions: inspected.toolActions,
        groups: inspected.groups,
        availabilityMessage: inspected.availabilityMessage,
        lastSuccessfulTarget: inspected.lastSuccessfulTarget ?? null,
        engineAdvice: inspected.engineAdvice ?? [],
        family: inspected.family,
        imageWidth: inspected.imageWidth ?? null,
        imageHeight: inspected.imageHeight ?? null,
      };
    } else if (demo === "new") {
      mockWheelState = {
        ...mockWheelState,
        mode: "new",
        files: [],
        compatibleFormats: [],
        batchActions: [],
        groups: [],
        imageWidth: null,
        imageHeight: null,
      };
    } else if (demo === "many") {
      const files = ["/Users/demo/Documents/Quarterly-Report.pdf"];
      const inspected = inspectFilesLocally(files);
      mockWheelState = {
        ...mockWheelState,
        mode: "convert",
        files,
        compatibleFormats: inspected.compatibleFormats,
        batchActions: inspected.batchActions,
        toolActions: inspected.toolActions,
        groups: inspected.groups,
        availabilityMessage: inspected.availabilityMessage,
        lastSuccessfulTarget: inspected.lastSuccessfulTarget ?? null,
        engineAdvice: inspected.engineAdvice ?? [],
        family: inspected.family,
        imageWidth: inspected.imageWidth ?? null,
        imageHeight: inspected.imageHeight ?? null,
      };
    } else if (demo === "empty") {
      mockWheelState = {
        ...mockWheelState,
        mode: "convert",
        files: [],
        compatibleFormats: [],
        batchActions: [],
        groups: [],
        availabilityMessage: "Drop local files here",
        imageWidth: null,
        imageHeight: null,
      };
    }
    return { ...mockWheelState };
  }
  return invoke<WheelStatePayload>("get_wheel_state");
}

export async function openWheelMode(mode: WheelMode, files: string[]): Promise<WheelStatePayload> {
  if (!isTauriRuntime()) {
    const inspected = inspectFilesLocally(files);
    mockWheelState = {
      ...mockWheelState,
      mode,
      files: [...files],
      compatibleFormats: inspected.compatibleFormats,
      batchActions: inspected.batchActions,
      toolActions: inspected.toolActions,
      groups: inspected.groups,
      availabilityMessage: inspected.availabilityMessage,
      lastSuccessfulTarget: inspected.lastSuccessfulTarget ?? null,
      engineAdvice: inspected.engineAdvice ?? [],
      family: inspected.family,
      imageWidth: inspected.imageWidth ?? null,
      imageHeight: inspected.imageHeight ?? null,
    };
    emitMockEvent("wheel:state", mockWheelState);
    return { ...mockWheelState };
  }
  return invoke<WheelStatePayload>("open_wheel_mode", { mode, files });
}

export async function switchWheelMode(mode: WheelMode): Promise<WheelStatePayload> {
  if (!isTauriRuntime()) {
    mockWheelState = { ...mockWheelState, mode };
    return { ...mockWheelState };
  }
  return invoke<WheelStatePayload>("switch_wheel_mode", { mode });
}

export async function inspectFiles(paths: string[]): Promise<InspectFilesResult> {
  if (!isTauriRuntime()) {
    return inspectFilesLocally(paths);
  }
  const raw = await invoke<Partial<InspectFilesResult> & { formats?: string[] }>("inspect_files", {
    paths,
  });
  return {
    files: raw.files ?? paths,
    compatibleFormats: raw.compatibleFormats ?? raw.formats ?? [],
    batchActions: raw.batchActions ?? [],
    toolActions: raw.toolActions ?? [],
    groups: raw.groups ?? [],
    availabilityMessage: raw.availabilityMessage ?? "",
    lastSuccessfulTarget: raw.lastSuccessfulTarget ?? null,
    engineAdvice: raw.engineAdvice ?? [],
    family: raw.family ?? null,
    imageWidth: raw.imageWidth ?? null,
    imageHeight: raw.imageHeight ?? null,
  };
}

/** Audio extensions that can produce a waveform preview in the Space QuickLook. */
export const AUDIO_WAVEFORM_EXTS: ReadonlySet<string> = new Set([
  "mp3",
  "wav",
  "flac",
  "ogg",
  "m4a",
  "aac",
  "wma",
  "opus",
  "aiff",
  "aif",
  "alac",
  "caf",
  "ac3",
  "eac3",
  "dts",
  "ape",
  "wv",
  "mp2",
  "amr",
  "au",
  "voc",
  "mka",
  "ra",
]);

export function isAudioWaveformPath(filePath: string): boolean {
  return AUDIO_WAVEFORM_EXTS.has(extLower(filePath));
}

function mockAudioPeaks(buckets: number): number[] {
  const n = Math.min(1024, Math.max(1, Math.floor(buckets)));
  const peaks: number[] = [];
  for (let i = 0; i < n; i += 1) {
    const t = n <= 1 ? 0 : i / (n - 1);
    peaks.push(Math.round(1000 * (0.35 + 0.6 * Math.abs(Math.sin(t * Math.PI * 3)))) / 1000);
  }
  return peaks;
}

export async function getAudioPeaks(
  path: string,
  buckets = 120,
): Promise<AudioPeaksResult> {
  const n = Math.min(1024, Math.max(1, Math.floor(buckets) || 120));
  if (!isTauriRuntime()) {
    return {
      ok: true,
      peaks: mockAudioPeaks(n),
      durationSeconds: 42,
      buckets: n,
      error: null,
    };
  }
  try {
    const raw = await invoke<{
      ok?: boolean;
      peaks?: number[];
      durationSeconds?: number;
      duration_seconds?: number;
      buckets?: number;
      error?: string | null;
    }>("get_audio_peaks", { path, buckets: n });
    const peaks = raw.peaks ?? [];
    const valid =
      raw.ok !== false &&
      peaks.length > 0 &&
      peaks.every((p) => Number.isFinite(p));
    if (!valid) {
      return {
        ok: false,
        peaks: [],
        durationSeconds: 0,
        buckets: 0,
        error: raw.error ?? "Invalid audio peaks",
      };
    }
    return {
      ok: true,
      peaks: peaks.map((p) => Math.min(1, Math.max(0, p))),
      durationSeconds: raw.durationSeconds ?? raw.duration_seconds ?? 0,
      buckets: raw.buckets ?? peaks.length,
      error: null,
    };
  } catch (err) {
    return {
      ok: false,
      peaks: [],
      durationSeconds: 0,
      buckets: 0,
      error: formatError(err),
    };
  }
}

export async function getThumbnail(path: string, size = 128): Promise<ThumbnailResult> {
  if (!isTauriRuntime()) {
    return {
      ok: true,
      pngBase64: makeDemoThumbnailSvg(extLower(path)),
      width: 128,
      height: 128,
      error: null,
    };
  }
  try {
    return await invoke<ThumbnailResult>("get_thumbnail", { path, size });
  } catch (err) {
    return {
      ok: false,
      pngBase64: null,
      width: null,
      height: null,
      error: formatError(err),
    };
  }
}

export async function executeConversion(
  paths: string[],
  formats: string[],
  options?: { rawMode?: boolean; mergePageSize?: string; mergeOrientation?: string },
): Promise<ConversionCompletePayload> {
  if (!isTauriRuntime()) {
    mockCancelRequested = false;
    const steps = [16, 44, 72, 94];
    for (const pct of steps) {
      if (mockCancelRequested) {
        const cancelled: ConversionCompletePayload = {
          success: false,
          results: [],
          error: "Conversion cancelled",
        };
        emitMockEvent("conversion:complete", cancelled);
        return cancelled;
      }
      const label =
        formats[0] === "COMBINE_PDF" ||
        formats[0] === "ANIMATE_GIF" ||
        formats[0] === "MERGE_PDF" ||
        formats[0] === "ZIP"
          ? `${paths.length} files → ${formats[0]}`
          : `${basename(paths[0] ?? "file")} → ${formats[0] ?? ""}`;
      emitMockEvent<ConversionProgressPayload>("conversion:progress", {
        percent: pct,
        label,
      });
      await new Promise((r) => setTimeout(r, 150));
    }

    const results: ConversionResult[] = [];
    const prefs = loadMockPrefs();
    for (const fmt of formats) {
      if (fmt === "COMBINE_PDF" || fmt === "ANIMATE_GIF" || fmt === "MERGE_PDF" || fmt === "ZIP") {
        const first = paths[0] ?? "/Users/demo/Desktop/file";
        // A lone folder archives to `<FolderName>.zip` next to it, keeping its full name.
        const folderName = basename(first);
        const stem =
          paths.length === 1 && folderName && !ARCHIVE_EXTS.has(extLower(first))
            ? folderName
            : basename(first).replace(/\.[^.]+$/, "") || "archive";
        const ext = fmt === "ZIP" ? "zip" : fmt === "ANIMATE_GIF" ? "gif" : "pdf";
        const targetFormat = fmt === "ZIP" ? "ZIP" : fmt === "ANIMATE_GIF" ? "GIF" : "PDF";
        const out = `${dirname(first)}/${stem}.${ext}`;
        results.push({ source: first, format: fmt, outputs: [out], error: null });
        prefs.recentConversions.unshift({
          sourceName: paths.length === 1 ? basename(first) : `${paths.length} files`,
          targetFormat,
          outputPath: out,
          timestampUtc: new Date().toISOString(),
        });
      } else {
        for (const src of paths) {
          const stem = basename(src).replace(/\.[^.]+$/, "") || "output";
          const srcExt = extLower(src);
          let out: string;
          if (fmt === "UNZIP") {
            out = `${dirname(src)}/${stem}`;
          } else if (isImageToolToken(fmt)) {
            const token = fmt.toUpperCase() as Parameters<typeof toolOutputSuffix>[0];
            out = `${dirname(src)}/${stem}${toolOutputSuffix(token)}.${toolOutputExtension(token, srcExt)}`;
          } else if (fmt === "REMOVE_BG") {
            out = srcExt === "png" ? `${dirname(src)}/${stem} 2.png` : `${dirname(src)}/${stem}.png`;
          } else if (fmt === "OPTIMIZE_PDF" || fmt === "PDFA" || fmt === "STRIP_METADATA") {
            out = `${dirname(src)}/${stem} 2.pdf`;
          } else if (fmt === "TRANSCRIBE") {
            out = `${dirname(src)}/${stem}.txt`;
          } else {
            out = `${dirname(src)}/${stem}.${fmt.toLowerCase()}`;
          }
          results.push({ source: src, format: fmt, outputs: [out], error: null });
          prefs.recentConversions.unshift({
            sourceName: basename(src),
            targetFormat: fmt,
            outputPath: out,
            timestampUtc: new Date().toISOString(),
          });
        }
      }
    }
    prefs.recentConversions = prefs.recentConversions.slice(0, 10);
    saveMockPrefs(prefs);
    const payload: ConversionCompletePayload = { success: true, results, error: null };
    emitMockEvent("conversion:complete", payload);
    return payload;
  }

  const rawMode = Boolean(options?.rawMode);
  const mergePageSize = options?.mergePageSize?.trim() ? options.mergePageSize : undefined;
  const mergeOrientation = options?.mergeOrientation?.trim()
    ? options.mergeOrientation
    : undefined;
  const res = await invoke<ConversionCompletePayload | ConversionResult[]>("execute_conversion", {
    paths,
    formats,
    rawMode,
    mergePageSize,
    mergeOrientation,
  });
  if (Array.isArray(res)) {
    const failed = res.find((r) => Boolean(r.error));
    return {
      success: !failed,
      results: res,
      error: failed?.error ?? null,
    };
  }
  return res;
}

export interface ManualCropRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export async function executeManualCrop(
  paths: string[],
  rect: ManualCropRect,
): Promise<ConversionCompletePayload> {
  if (!isTauriRuntime()) {
    mockCancelRequested = false;
    const steps = [24, 68, 96];
    for (const pct of steps) {
      if (mockCancelRequested) {
        const cancelled: ConversionCompletePayload = {
          success: false,
          results: [],
          error: "Conversion cancelled",
        };
        emitMockEvent("conversion:complete", cancelled);
        return cancelled;
      }
      emitMockEvent<ConversionProgressPayload>("conversion:progress", {
        percent: pct,
        label: `${basename(paths[0] ?? "image")} → Manual Crop`,
      });
      await new Promise((r) => setTimeout(r, 80));
    }

    const results: ConversionResult[] = [];
    const prefs = loadMockPrefs();
    for (const src of paths) {
      const stem = basename(src).replace(/\.[^.]+$/, "") || "output";
      const outExt = toolOutputExtension("CROP_1_1", extLower(src));
      const out = `${dirname(src)}/${stem}-cropped.${outExt}`;
      results.push({ source: src, format: "CROP_MANUAL", outputs: [out], error: null });
      prefs.recentConversions.unshift({
        sourceName: basename(src),
        targetFormat: "CROP_MANUAL",
        outputPath: out,
        timestampUtc: new Date().toISOString(),
      });
    }
    prefs.recentConversions = prefs.recentConversions.slice(0, 10);
    saveMockPrefs(prefs);
    const payload: ConversionCompletePayload = { success: true, results, error: null };
    emitMockEvent("conversion:complete", payload);
    return payload;
  }

  const res = await invoke<ConversionCompletePayload | ConversionResult[]>("execute_manual_crop", {
    paths,
    x: rect.x,
    y: rect.y,
    width: rect.width,
    height: rect.height,
  });
  if (Array.isArray(res)) {
    const failed = res.find((r) => Boolean(r.error));
    return {
      success: !failed,
      results: res,
      error: failed?.error ?? null,
    };
  }
  return res;
}

export async function cancelConversion(): Promise<void> {
  if (!isTauriRuntime()) {
    mockCancelRequested = true;
    return;
  }
  await invoke<void>("cancel_conversion");
}

export async function executeCreateNew(
  kindId: string,
  targetFolder?: string | null,
): Promise<CreateNewResult> {
  if (!isTauriRuntime()) {
    const folder = targetFolder || "/Users/demo/Desktop";
    const match = MOCK_BUILT_IN_KINDS.find((k) => k.id === kindId);
    const filename =
      kindId === "folder"
        ? "untitled folder"
        : kindId === "clipboard"
          ? "Clipboard 2026-11-17 at 16.10.00.png"
          : `Untitled.${match?.extension ?? "txt"}`;
    await new Promise((r) => setTimeout(r, 120));
    return {
      path: `${folder}/${filename}`,
      kindId,
      revealed: true,
      renameTriggered: loadMockPrefs().autoRenameOnCreate,
      fallbackUsed: false,
    };
  }
  return invoke<CreateNewResult>("execute_create_new", {
    kindId,
    targetFolder: targetFolder ?? null,
  });
}

export async function getNewFileKinds(): Promise<NewFileKindsResponse> {
  if (!isTauriRuntime()) {
    return {
      kinds: MOCK_BUILT_IN_KINDS,
      templates: MOCK_TEMPLATES,
      clipboard: {
        available: true,
        kind: "image",
        extension: "png",
        types: ["public.png"],
      },
    };
  }
  const raw = await invoke<NewFileKindsResponse | NewFileKindInfo[]>("get_new_file_kinds");
  if (Array.isArray(raw)) {
    return { kinds: raw, templates: [] };
  }
  return {
    kinds: raw.kinds ?? [],
    templates: raw.templates ?? [],
    clipboard: raw.clipboard,
  };
}

function mergePreferredFormats(
  defaults: Record<string, string[]>,
  incoming?: Record<string, string[]>,
): Record<string, string[]> {
  const merged: Record<string, string[]> = {};
  for (const [fam, defList] of Object.entries(defaults)) {
    const custom = incoming?.[fam];
    if (Array.isArray(custom) && custom.length > 0) {
      const next = [...custom];
      const upper = new Set(next.map((f) => f.toUpperCase()));
      for (const d of defList) {
        if (!upper.has(d.toUpperCase())) next.push(d);
      }
      merged[fam] = next;
    } else {
      merged[fam] = [...defList];
    }
  }
  if (incoming) {
    for (const [fam, list] of Object.entries(incoming)) {
      if (!(fam in merged) && Array.isArray(list)) {
        merged[fam] = [...list];
      }
    }
  }
  return merged;
}

export async function getPreferences(): Promise<AppPreferences> {
  const defaults = defaultPreferences();
  if (!isTauriRuntime()) {
    const raw = loadMockPrefs();
    return {
      ...defaults,
      ...raw,
      auraEnabled: typeof raw.auraEnabled === "boolean" ? raw.auraEnabled : defaults.auraEnabled,
      hapticIntensity: normalizeHapticIntensity(raw.hapticIntensity),
      language: normalizeLanguage(raw.language),
      preferredFormats: mergePreferredFormats(defaults.preferredFormats, raw.preferredFormats),
    };
  }
  const raw = await invoke<Partial<AppPreferences>>("get_preferences");
  return {
    ...defaults,
    ...raw,
    auraEnabled: typeof raw.auraEnabled === "boolean" ? raw.auraEnabled : defaults.auraEnabled,
    hapticIntensity: normalizeHapticIntensity(raw.hapticIntensity),
    language: normalizeLanguage(raw.language),
    preferredFormats: mergePreferredFormats(defaults.preferredFormats, raw.preferredFormats),
  };
}

/** Engines the app can install with one click (Homebrew). */
export type InstallableEngine = "pandoc" | "ffmpeg" | "ghostscript";

/** Exports the preferences to a JSON file chosen with the native save panel. */
export async function exportSettingsFile(): Promise<string | null> {
  if (!isTauriRuntime()) {
    return "/Users/mock/Downloads/FLIP-settings-20261216.json";
  }
  return invoke<string | null>("export_settings_file");
}

/** Imports preferences from a JSON file chosen with the native open panel. */
export async function importSettingsFile(): Promise<string | null> {
  if (!isTauriRuntime()) {
    return "/Users/mock/Downloads/FLIP-settings-20261216.json";
  }
  return invoke<string | null>("import_settings_file");
}

/** Downloads the latest macOS package into ~/Downloads and verifies its SHA-256. */
export async function downloadUpdate(repoUrl?: string): Promise<{ path: string; name: string; sha256: string }> {
  if (!isTauriRuntime()) {
    return { path: `/Users/mock/Downloads/${repoUrl ? "FLIP" : "FLIP"}-1.0.0-macOS.dmg`, name: "FLIP-1.0.0-macOS.dmg", sha256: "0".repeat(64) };
  }
  return invoke<{ path: string; name: string; sha256: string }>("download_update", { repoUrl: repoUrl ?? null });
}

/** The first characters of a text file, for the Space preview. */
export async function getTextPreview(path: string): Promise<{ text: string; truncated: boolean; bytes: number }> {
  if (!isTauriRuntime()) {
    return { text: `Preview of ${path}`, truncated: false, bytes: 24 };
  }
  return invoke<{ text: string; truncated: boolean; bytes: number }>("get_text_preview", { path });
}

/** Hides the engine suggestion for this engine from now on. */
export async function dismissEngineAdvice(engine: string): Promise<AppPreferences> {
  if (!isTauriRuntime()) {
    const prefs = await getPreferences();
    return prefs;
  }
  return invoke<AppPreferences>("dismiss_engine_advice", { engine });
}

/**
 * Installs an optional engine through Homebrew and resolves with its log. The wheel suggests
 * these when a missing engine would unlock formats; the Settings screen runs them.
 */
export async function installEngine(
  engine: InstallableEngine,
): Promise<{ ok: boolean; engine: string; log: string }> {
  if (!isTauriRuntime()) {
    return { ok: true, engine, log: `Mock install of ${engine}: nothing changed.` };
  }
  return invoke<{ ok: boolean; engine: string; log: string }>("install_engine", { engine });
}

export async function savePreferences(prefs: AppPreferences): Promise<AppPreferences> {
  const defaults = defaultPreferences();
  const sanitized: AppPreferences = {
    ...prefs,
    auraEnabled: typeof prefs.auraEnabled === "boolean" ? prefs.auraEnabled : defaults.auraEnabled,
    hapticIntensity: normalizeHapticIntensity(prefs.hapticIntensity),
    language: normalizeLanguage(prefs.language),
  };
  if (!isTauriRuntime()) {
    saveMockPrefs(sanitized);
    emitMockEvent("prefs:changed", sanitized);
    return sanitized;
  }
  const raw = await invoke<AppPreferences | void>("save_preferences", { prefs: sanitized });
  return raw
    ? {
        ...raw,
        auraEnabled: typeof raw.auraEnabled === "boolean" ? raw.auraEnabled : defaults.auraEnabled,
        hapticIntensity: normalizeHapticIntensity(raw.hapticIntensity),
        language: normalizeLanguage(raw.language),
      }
    : sanitized;
}

export async function getEngineStatus(): Promise<EngineStatus> {
  if (!isTauriRuntime()) {
    const platform: RuntimePlatform = "macos";
    applyRuntimePlatformAttribute(platform);
    return {
      platform,
      ffmpeg: "/opt/homebrew/bin/ffmpeg",
      ffprobe: "/opt/homebrew/bin/ffprobe",
      pandoc: null,
      whisper: "/opt/homebrew/bin/whisper-cli",
      whisperModel: "/Users/demo/Library/Application Support/FLIP/models/ggml-small.bin",
      ghostscript: "/opt/homebrew/bin/gs",
      bridge: "/Applications/FLIP.app/Contents/Resources/flip-macos-bridge",
      pages: true,
      numbers: true,
      keynote: false,
      nativeFrameworks: {
        imageIO: true,
        pdfKit: true,
        visionOcr: true,
        avFoundation: true,
      },
    };
  }
  const raw = await invoke<Partial<EngineStatus> & { tools?: DetectedTools }>("get_engine_status");
  const platform: RuntimePlatform =
    raw.platform === "linux" || raw.platform === "macos"
      ? raw.platform
      : detectRuntimePlatform();
  applyRuntimePlatformAttribute(platform);
  const base: DetectedTools = raw.tools
    ? {
        ...raw.tools,
        whisper: raw.tools.whisper ?? null,
        whisperModel: raw.tools.whisperModel ?? null,
        ghostscript: raw.tools.ghostscript ?? null,
      }
    : {
        ffmpeg: raw.ffmpeg ?? null,
        ffprobe: raw.ffprobe ?? null,
        pandoc: raw.pandoc ?? null,
        whisper: raw.whisper ?? null,
        whisperModel: raw.whisperModel ?? null,
        ghostscript: raw.ghostscript ?? null,
        bridge: raw.bridge ?? null,
        pages: Boolean(raw.pages),
        numbers: Boolean(raw.numbers),
        keynote: Boolean(raw.keynote),
      };
  return {
    ...base,
    platform,
    nativeFrameworks: raw.nativeFrameworks ?? {
      imageIO: true,
      pdfKit: true,
      visionOcr: true,
      avFoundation: true,
    },
  };
}

export async function getPermissionsStatus(): Promise<PermissionsStatus> {
  if (!isTauriRuntime()) {
    return { ...mockPermissions };
  }
  return invoke<PermissionsStatus>("get_permissions_status");
}

export async function requestPermission(kind: PermissionRequestKind): Promise<PermissionsStatus> {
  if (!isTauriRuntime()) {
    if (
      kind === "accessibility_prompt" ||
      kind === "open_accessibility" ||
      kind === "open_input_monitoring"
    ) {
      mockPermissions = { ...mockPermissions, accessibility: true, inputMonitoring: true };
    } else if (kind === "open_automation") {
      mockPermissions = { ...mockPermissions, automationFinder: "granted" };
    }
    return { ...mockPermissions };
  }
  return invoke<PermissionsStatus>("request_permission", { kind });
}

export async function playWheelFeedback(kind: FeedbackKind): Promise<void> {
  if (!isTauriRuntime()) return;
  try {
    await invoke<void>("play_wheel_feedback", { kind });
  } catch {
    // non-fatal feedback failure
  }
}

export async function dismissWheel(reason: string): Promise<void> {
  if (!isTauriRuntime()) {
    emitMockEvent("wheel:escape", { reason });
    return;
  }
  await invoke<void>("dismiss_wheel", { reason });
}

export async function openWindow(label: "settings" | "batch" | "onboarding" | "wheel"): Promise<void> {
  if (!isTauriRuntime()) {
    window.location.hash = `#${label}`;
    return;
  }
  await invoke<void>("open_window", { label });
}

export async function openTemplatesFolder(): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke<void>("open_templates_folder");
}

export async function revealLogs(): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke<void>("reveal_logs");
}

export async function revealInFinder(paths: string[]): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke<void>("reveal_in_finder", { paths });
}

export async function getRecentConversions(): Promise<RecentConversion[]> {
  if (!isTauriRuntime()) {
    return loadMockPrefs().recentConversions;
  }
  return invoke<RecentConversion[]>("get_recent_conversions");
}

export interface UndoLastPayload {
  undone: boolean;
  movedToTrash: number;
  restoredOriginals: number;
  message: string;
}

export async function undoLastConversion(): Promise<UndoLastPayload> {
  if (!isTauriRuntime()) {
    return { undone: false, movedToTrash: 0, restoredOriginals: 0, message: "No files from the last conversion to undo." };
  }
  return invoke<UndoLastPayload>("undo_last_conversion");
}

const NO_HYPRLAND_SETUP: HyprlandSetupStatus = {
  available: false,
  installed: false,
  complete: false,
  ownShortcut: false,
  shortcutTakenBy: null,
  dragKeyUnsupported: false,
  configPath: null,
  backupPath: null,
};

export async function getHyprlandSetup(): Promise<HyprlandSetupStatus> {
  if (!isTauriRuntime()) return { ...NO_HYPRLAND_SETUP };
  return (await invoke<HyprlandSetupStatus | null>("get_hyprland_setup")) ?? { ...NO_HYPRLAND_SETUP };
}

export async function installHyprlandSetup(): Promise<HyprlandSetupStatus> {
  if (!isTauriRuntime()) return { ...NO_HYPRLAND_SETUP };
  return invoke<HyprlandSetupStatus>("install_hyprland_setup");
}

export async function uninstallHyprlandSetup(): Promise<HyprlandSetupStatus> {
  if (!isTauriRuntime()) return { ...NO_HYPRLAND_SETUP };
  return invoke<HyprlandSetupStatus>("uninstall_hyprland_setup");
}

export async function getQuickActionsStatus(): Promise<QuickActionsStatus> {
  if (!isTauriRuntime()) {
    return { ...mockQuickActions };
  }
  return invoke<QuickActionsStatus>("get_quick_actions_status");
}

export async function installFinderQuickActions(
  installCli = false,
): Promise<QuickActionsStatus> {
  if (!isTauriRuntime()) {
    mockQuickActions = {
      ...mockQuickActions,
      convertInstalled: true,
      newFileInstalled: true,
      cliSymlinkPath: installCli
        ? "/Users/demo/.local/bin/flip"
        : mockQuickActions.cliSymlinkPath,
    };
    return { ...mockQuickActions };
  }
  return invoke<QuickActionsStatus>("install_finder_quick_actions", { installCli });
}

export async function uninstallFinderQuickActions(
  removeCli = false,
): Promise<QuickActionsStatus> {
  if (!isTauriRuntime()) {
    mockQuickActions = {
      ...mockQuickActions,
      convertInstalled: false,
      newFileInstalled: false,
      cliSymlinkPath: removeCli ? null : mockQuickActions.cliSymlinkPath,
    };
    return { ...mockQuickActions };
  }
  return invoke<QuickActionsStatus>("uninstall_finder_quick_actions", { removeCli });
}

export async function checkForUpdates(repoUrl?: string): Promise<UpdateCheckResult> {
  if (!isTauriRuntime()) {
    return {
      currentVersion: APP_VERSION,
      latestTag: `v${APP_VERSION}`,
      releaseName: `FLIP ${APP_VERSION}`,
      htmlUrl: "https://github.com/thetinyfoundry/FLIP/releases",
      publishedAt: new Date().toISOString(),
      body: "Browser preview mock release check (you are up to date).",
      updateAvailable: false,
      checkedAtUtc: new Date().toISOString(),
    };
  }
  return invoke<UpdateCheckResult>("check_for_updates", { repoUrl: repoUrl ?? null });
}

export async function openReleaseUrl(url: string): Promise<void> {
  const trimmed = url.trim();
  if (!trimmed.toLowerCase().startsWith("https://github.com/")) {
    throw new Error("Release URL must start with https://github.com/.");
  }
  if (!isTauriRuntime()) {
    if (typeof window !== "undefined" && typeof window.open === "function") {
      window.open(trimmed, "_blank", "noopener,noreferrer");
    }
    return;
  }
  await invoke<void>("open_release_url", { url: trimmed });
}

/** Opens Settings on a specific tab ("engines", "about", …). */
export async function openSettingsTab(tab: string): Promise<void> {
  if (!isTauriRuntime()) {
    return;
  }
  await invoke<void>("open_settings_tab", { tab });
}

export async function consumeSettingsNavigation(): Promise<SettingsNavigatePayload | null> {
  if (!isTauriRuntime()) {
    return null;
  }
  return invoke<SettingsNavigatePayload | null>("consume_settings_navigation");
}

export async function getDiagnosticsReport(): Promise<string> {
  if (!isTauriRuntime()) {
    return [
      "# FLIP Diagnostics Report",
      "",
      `Generated (UTC): ${new Date().toISOString()}`,
      "",
      "## App & System",
      `- **FLIP Version**: ${APP_VERSION} (\`com.thetinyfoundry.flip.mac\`, arm64)`,
      "- **macOS**: macOS 27.2.1 (26B131) [Browser Preview]",
      "",
      "## Engines & Frameworks",
      "- **Swift Bridge**: Detected (`/Applications/FLIP.app/Contents/Resources/flip-macos-bridge`)",
      "- **Native Apple Frameworks**: ImageIO, PDFKit, Vision OCR, AVFoundation (Ready)",
      "- **FFmpeg**: Detected (`/opt/homebrew/bin/ffmpeg`)",
      "- **Pandoc**: Not Found",
      "",
      "## Recent Events (last 60 lines of `events.jsonl`, redacted)",
      "```jsonl",
      '{"utc":"2026-11-17T20:00:00Z","name":"wheel.open","detail":{"mode":"convert","path":"~/Desktop/sample.heic"}}',
      "```",
      "",
    ].join("\n");
  }
  return invoke<string>("get_diagnostics_report");
}

export interface CopyTextResult {
  ok: boolean;
  method: "clipboard" | "execCommand" | "manual";
  error?: string;
}

export interface CopyDiagnosticsResult extends CopyTextResult {
  report: string;
}

export async function copyTextWithFallback(text: string): Promise<CopyTextResult> {
  try {
    if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return { ok: true, method: "clipboard" };
    }
  } catch {
    // Fall through to execCommand fallback
  }

  try {
    if (
      typeof document !== "undefined" &&
      document.body &&
      typeof document.execCommand === "function"
    ) {
      const ta = document.createElement("textarea");
      ta.value = text;
      ta.setAttribute("readonly", "true");
      ta.style.position = "fixed";
      ta.style.left = "-9999px";
      ta.style.top = "0";
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand("copy");
      document.body.removeChild(ta);
      if (ok) {
        return { ok: true, method: "execCommand" };
      }
    }
  } catch {
    // Fall through to manual fallback
  }

  return {
    ok: false,
    method: "manual",
    error: "Clipboard access unavailable; copy diagnostics manually.",
  };
}

export async function copyDiagnosticsToClipboard(): Promise<CopyDiagnosticsResult> {
  const report = await getDiagnosticsReport();
  const res = await copyTextWithFallback(report);
  return { ...res, report };
}

// ---------- Batch Handoff Helpers ----------

export function storeBatchHandoff(
  files: string[],
  results?: ConversionResult[],
): void {
  try {
    localStorage.setItem(BATCH_HANDOFF_STORAGE_KEY, JSON.stringify(files));
    if (results) {
      localStorage.setItem(BATCH_RESULTS_STORAGE_KEY, JSON.stringify(results));
    } else {
      localStorage.removeItem(BATCH_RESULTS_STORAGE_KEY);
    }
  } catch {
    // ignore storage errors
  }
}

export function consumeBatchHandoff(): {
  files: string[];
  results: ConversionResult[] | null;
} {
  let files: string[] = [];
  let results: ConversionResult[] | null = null;
  try {
    const rawFiles = localStorage.getItem(BATCH_HANDOFF_STORAGE_KEY);
    if (rawFiles) {
      files = JSON.parse(rawFiles);
      localStorage.removeItem(BATCH_HANDOFF_STORAGE_KEY);
    }
    const rawResults = localStorage.getItem(BATCH_RESULTS_STORAGE_KEY);
    if (rawResults) {
      results = JSON.parse(rawResults);
      localStorage.removeItem(BATCH_RESULTS_STORAGE_KEY);
    }
  } catch {
    // ignore
  }
  return { files, results };
}

export async function openBatchWithFiles(
  files: string[],
  results?: ConversionResult[],
): Promise<void> {
  storeBatchHandoff(files, results);
  if (isTauriRuntime()) {
    try {
      await emit("batch:files", { files, results: results ?? null });
    } catch {
      // ignore emit failure
    }
  }
  await openWindow("batch");
}

// ---------- Event Listeners ----------

async function subscribeEvent<T>(
  eventName: string,
  handler: (payload: T) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    let set = mockEventListeners.get(eventName);
    if (!set) {
      set = new Set();
      mockEventListeners.set(eventName, set);
    }
    const wrapped = (p: unknown) => handler(p as T);
    set.add(wrapped);
    return () => {
      set?.delete(wrapped);
    };
  }
  return listen<T>(eventName, (event) => handler(event.payload));
}

export const events = {
  onWheelState: (cb: (p: WheelStatePayload) => void) =>
    subscribeEvent<WheelStatePayload>("wheel:state", cb),
  onWheelDragFiles: (cb: (p: WheelDragFilesPayload) => void) =>
    subscribeEvent<WheelDragFilesPayload>("wheel:drag-files", cb),
  onWheelPointerMove: (cb: (p: WheelPointerMovePayload) => void) =>
    subscribeEvent<WheelPointerMovePayload>("wheel:pointer-move", cb),
  onWheelPointerRelease: (cb: (p: WheelPointerReleasePayload) => void) =>
    subscribeEvent<WheelPointerReleasePayload>("wheel:pointer-release", cb),
  onWheelEscape: (cb: (p: Record<string, unknown>) => void) =>
    subscribeEvent<Record<string, unknown>>("wheel:escape", cb),
  onWheelToggleRaw: (cb: () => void) =>
    subscribeEvent<Record<string, unknown>>("wheel:toggle-raw", () => cb()),
  onWheelToggleFace: (cb: () => void) =>
    subscribeEvent<Record<string, unknown>>("wheel:toggle-face", () => cb()),
  onWheelCycleMergeSize: (cb: () => void) =>
    subscribeEvent<Record<string, unknown>>("wheel:cycle-merge-size", () => cb()),
  onWheelToggleGroup: (cb: () => void) =>
    subscribeEvent<Record<string, unknown>>("wheel:toggle-group", () => cb()),
  onWheelSpace: (cb: () => void) =>
    subscribeEvent<Record<string, unknown>>("wheel:space", () => cb()),
  onConversionProgress: (cb: (p: ConversionProgressPayload) => void) =>
    subscribeEvent<ConversionProgressPayload>("conversion:progress", cb),
  onConversionComplete: (cb: (p: ConversionCompletePayload) => void) =>
    subscribeEvent<ConversionCompletePayload>("conversion:complete", cb),
  onBatchFiles: (cb: (p: { files: string[]; results?: ConversionResult[] | null }) => void) =>
    subscribeEvent<{ files: string[]; results?: ConversionResult[] | null }>("batch:files", cb),
  onSettingsNavigate: (cb: (p: SettingsNavigatePayload) => void) =>
    subscribeEvent<SettingsNavigatePayload>("settings:navigate", cb),
  onTemplatesChanged: (cb: (p: { count: number }) => void) =>
    subscribeEvent<{ count: number }>("templates:changed", cb),
  onPrefsChanged: (cb: (p: AppPreferences) => void) =>
    subscribeEvent<AppPreferences>("prefs:changed", cb),
};

export interface NativeDragDropCallbacks {
  onEnter?: (paths: string[], logicalX: number, logicalY: number) => void;
  onOver?: (logicalX: number, logicalY: number) => void;
  onDrop?: (paths: string[], logicalX: number, logicalY: number) => void;
  onLeave?: () => void;
}

export async function subscribeNativeDragDrop(
  callbacks: NativeDragDropCallbacks,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  try {
    const webview = getCurrentWebview();
    return await webview.onDragDropEvent((event) => {
      const dpr = window.devicePixelRatio || 1;
      const toLogical = (pos: { x: number; y: number }) =>
        pos.x > 440 * 1.25 || pos.y > 440 * 1.25
          ? { x: pos.x / dpr, y: pos.y / dpr }
          : { x: pos.x, y: pos.y };
      const p = event.payload;
      if (p.type === "enter") {
        const pt = toLogical(p.position);
        callbacks.onEnter?.(p.paths, pt.x, pt.y);
      } else if (p.type === "over") {
        const pt = toLogical(p.position);
        callbacks.onOver?.(pt.x, pt.y);
      } else if (p.type === "drop") {
        const pt = toLogical(p.position);
        callbacks.onDrop?.(p.paths, pt.x, pt.y);
      } else if (p.type === "leave") {
        callbacks.onLeave?.();
      }
    });
  } catch {
    return () => {};
  }
}
