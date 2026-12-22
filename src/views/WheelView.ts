import {
  localizeAvailabilityMessage,
  localizeDisabledReason,
  localizeNewKindName,
  normalizeLanguage,
  t,
} from "../i18n";
import { getFormatMeta, getNewKindMeta, getToolGroupMeta, UI_ICONS } from "../icons";
import {
  contrastRatio,
  normalizeHexColor,
  readableTextColor,
  suggestedTextBackgroundPair,
  wcagGrade,
} from "../contrast";
import {
  buildToolEntries,
  computeScaledDimensions,
  isImageToolToken,
  type ToolGroupId,
} from "../imageTools";
import {
  applyRuntimePlatformAttribute,
  cancelConversion,
  copyDiagnosticsToClipboard,
  copyTextWithFallback,
  dismissEngineAdvice,
  dismissWheel,
  escapeHtml,
  events,
  executeConversion,
  executeCreateNew,
  executeManualCrop,
  formatError,
  detectRuntimePlatform,
  getEngineStatus,
  getNewFileKinds,
  getPreferences,
  getTextPreview,
  getAudioPeaks,
  getThumbnail,
  isAudioWaveformPath,
  getWheelState,
  inspectFiles,
  isTauriRuntime,
  openBatchWithFiles,
  openSettingsTab,
  openWheelMode,
  openWindow,
  playWheelFeedback,
  subscribeNativeDragDrop,
  switchWheelMode,
  basename,
  dirname,
  extLower,
} from "../ipc";
import { openMeshStudio } from "../meshStudioIpc";
import { openHeroStudio } from "./HeroStudio";
import type {
  AppPreferences,
  ConversionCompletePayload,
  ConversionResult,
  EngineStatus,
  EngineAdvice,
  FileGroup,
  NewFileKindInfo,
  UserTemplateInfo,
  WheelMode,
  WheelStatePayload,
} from "../types";
import {
  DRAG_DWELL_MS,
  formatCompletionAnnouncement,
  formatPageFlipAnnouncement,
  formatProgressMilestoneAnnouncement,
  formatSectorAriaLabel,
  formatWheelOpenAnnouncement,
  getProgressMilestoneBucket,
  GROUP_BY_TYPE_TOKEN,
  getSectorAtPoint,
  getSectorCenter,
  LAST_TARGET_ARC_COLOR,
  lastTargetArcSvgPath,
  lastTargetIndexOf,
  mergePageSizeFlags,
  nextMergePageSizeOption,
  normalizeMergePageSizeOption,
  type MergePageSizeOption,
  orderFormats,
  paginateWheelItems,
  polarToCartesian,
  progressArcSvgPath,
  progressRaySegment,
  progressTipPoint,
  sectorSvgPath,
  shortestAngularDistanceDeg,
  WHEEL_CANVAS_SIZE,
  WHEEL_CENTER,
  WHEEL_OUTER_MAX_RADIUS,
  WHEEL_OUTER_RADIUS,
  WHEEL_PROGRESS_RADIUS,
  type PaginatedSlot,
} from "../wheelGeometry";
import {
  createWheelSpringField,
  resolveEventStepDt,
  type WheelSpringField,
  type WheelSpringStepResult,
} from "../wheelPhysics";

interface WheelActionItem {
  id: string;
  label: string;
  subtitle: string;
  accent: string;
  iconSvg: string;
  enabled: boolean;
  disabledReason?: string;
  /** Tools face: this slot opens a sub-page of presets (Crop, Rotate, Scale) instead of acting. */
  groupId?: ToolGroupId;
  /** Tools face: this slot returns from a sub-page to the first page of tools. */
  isUp?: boolean;
  /** Group-by-type face: this slot carries that kind's shared targets instead of the whole selection's. */
  groupTargets?: string[];
}

type WheelPhase = "idle" | "converting" | "success" | "error";

/** The wheel has two faces for a selection of images: output formats, and image tools. */
type WheelFace = "formats" | "tools";

/** Where a navigation slot leads: another page of the same list, or into/out of a tool group. */
type SlotNavigation =
  | { kind: "page"; page: number }
  | { kind: "group"; group: ToolGroupId | null }
  | { kind: "typeGroup"; group: FileGroup | null };

const TOOLS_UP_ITEM_ID = "__tools-up__";
/** Group-by-type face: this slot returns from a kind's targets to the kind picker. */
const TYPE_GROUP_UP_ITEM_ID = "__type-group-up__";
/** `WAVEFORM_PNG`: the audio-selection tool token exported by the Rust engine/host. */
export const WAVEFORM_PNG_TOKEN = "WAVEFORM_PNG";
/** `OPEN_MESH_STUDIO`: host token for a selection Mesh Studio can open (PNG/JPG/JPEG/WEBP). */
export const OPEN_MESH_STUDIO_TOKEN = "OPEN_MESH_STUDIO";
/** `HERO_RETARGET`: host token for a 3D selection Hero Studio can retarget (FBX/GLB/GLTF/OBJ). */
export const HERO_RETARGET_TOKEN = "HERO_RETARGET";
const OUTER_ARC_RADIUS = 184;
const OUTER_ARC_STEP_DEG = 22;
const OUTER_ARC_INNER_R = 162;
const OUTER_ARC_OUTER_R = 214;
const OUTER_PILL_HEIGHT = 26;
const OUTER_PILL_HIT_PAD = 6;
/** Accumulated wheel delta (px) needed to move the selection one sector. */
const WHEEL_SECTOR_STEP_PX = 50;
/** Extensions shown as text in the Space QuickLook preview instead of an image. */
const TEXT_PREVIEW_EXTENSIONS = new Set([
  "txt",
  "md",
  "csv",
  "tsv",
  "json",
  "yaml",
  "yml",
  "toml",
  "xml",
  "ini",
  "log",
  "rst",
]);

/** True when the Space preview should render the file as scrollable text. */
export function isTextPreviewPath(path: string): boolean {
  return TEXT_PREVIEW_EXTENSIONS.has(extLower(path));
}

export interface ContainedImageRect {
  left: number;
  top: number;
  width: number;
  height: number;
}

/**
 * Computes the rendered image rectangle for `object-fit: contain` inside a stage of size
 * `stageW x stageH`. Falls back to the full stage rect if natural image dimensions are not
 * loaded yet.
 */
export function computeContainedImageRect(
  stageW: number,
  stageH: number,
  naturalW: number,
  naturalH: number,
): ContainedImageRect {
  const safeW = Number.isFinite(stageW) && stageW > 0 ? stageW : 0;
  const safeH = Number.isFinite(stageH) && stageH > 0 ? stageH : 0;
  if (
    !Number.isFinite(naturalW) ||
    !Number.isFinite(naturalH) ||
    naturalW <= 0 ||
    naturalH <= 0 ||
    safeW <= 0 ||
    safeH <= 0
  ) {
    return { left: 0, top: 0, width: safeW, height: safeH };
  }
  const scale = Math.min(safeW / naturalW, safeH / naturalH);
  const width = naturalW * scale;
  const height = naturalH * scale;
  return {
    left: (safeW - width) / 2,
    top: (safeH - height) / 2,
    width,
    height,
  };
}

function estimateOuterPillWidth(label: string): number {
  return Math.max(64, Math.ceil(37 + label.length * 6.2));
}

function outerCapsuleDistance(
  px: number,
  py: number,
  item: { x: number; y: number; width: number; height: number },
): number {
  const dx = Math.abs(px - item.x);
  const dy = Math.abs(py - item.y);
  const hw = item.width / 2;
  const hh = item.height / 2;
  const coreHw = Math.max(0, hw - hh);
  const qx = Math.max(0, dx - coreHw);
  return Math.hypot(qx, dy) - hh;
}

interface OuterSubItem {
  token: string;
  label: string;
  subtitle: string;
  accent: string;
  iconSvg: string;
  x: number;
  y: number;
  width: number;
  height: number;
  angleDeg: number;
}


export interface WaveformBar {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** Clamps a raw peak into the drawable 0...1 range; non-finite values become 0. */
export function clampWaveformPeak(value: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.min(1, Math.max(0, value));
}

/**
 * Pure peaks-to-geometry mapping for the Space audio waveform: one centred bar per
 * bucket, with a minimum height so silent stretches still draw. Empty/invalid input
 * yields no bars.
 */
export function waveformBars(
  peaks: readonly number[],
  width: number,
  height: number,
  gap = 1,
): WaveformBar[] {
  const w = Number.isFinite(width) && width > 0 ? width : 0;
  const h = Number.isFinite(height) && height > 0 ? height : 0;
  const list = (peaks ?? []).filter((p) => Number.isFinite(p));
  if (w <= 0 || h <= 0 || list.length === 0) return [];
  const safeGap = Number.isFinite(gap) && gap >= 0 ? gap : 0;
  const slot = w / list.length;
  const barWidth = Math.max(1, Math.floor(slot) - safeGap);
  const bars: WaveformBar[] = [];
  for (let i = 0; i < list.length; i += 1) {
    const peak = clampWaveformPeak(list[i]);
    const barHeight = Math.max(2, Math.round(peak * h));
    bars.push({
      x: i * slot + (slot - barWidth) / 2,
      y: (h - barHeight) / 2,
      width: barWidth,
      height: barHeight,
    });
  }
  return bars;
}

/** Formats a duration in seconds as `m:ss` (or `h:mm:ss` past an hour). */
export function formatAudioDuration(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return "0:00";
  const total = Math.round(seconds);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const ss = String(s).padStart(2, "0");
  if (h > 0) return `${h}:${String(m).padStart(2, "0")}:${ss}`;
  return `${m}:${ss}`;
}

export function mountWheelView(root: HTMLElement): () => void {
  document.documentElement.dataset.route = "wheel";
  applyRuntimePlatformAttribute();
  if (!isTauriRuntime()) {
    document.body.classList.add("wheel-browser-preview");
  } else {
    document.body.classList.remove("wheel-browser-preview");
  }

  let disposed = false;
  let prefs: AppPreferences | null = null;
  let engines: EngineStatus | null = null;
  let builtInKinds: NewFileKindInfo[] = [];
  let userTemplates: UserTemplateInfo[] = [];

  let state: WheelStatePayload = {
    mode: "convert",
    files: [],
    isDrag: false,
    targetFolder: "/Users/demo/Desktop",
    compatibleFormats: [],
    batchActions: [],
    toolActions: [],
    groups: [],
    originX: WHEEL_CENTER,
    originY: WHEEL_CENTER,
    availabilityMessage: "",
    lastSuccessfulTarget: null,
    engineAdvice: [],
    family: null,
    imageWidth: null,
    imageHeight: null,
  };

  let page = 0;
  let slots: PaginatedSlot<WheelActionItem>[] = [];
  let totalPages = 1;
  let activeIndex = -1;
  let wheelDeltaAccum = 0;
  let wheelDeltaDirection = 0;
  let phase: WheelPhase = "idle";
  let closing = false;
  let isDragHovering = false;
  // Files of the drag now over the wheel. The compositor names them once, on
  // enter, which can come before the wheel has finished opening.
  let hoveredDragPaths: string[] = [];
  let hoveredDragAttempts = 0;
  let hoveredDragAt = 0;
  let adoptingHoveredDrag = false;
  let stateEpoch = 0;

  // Progress animation state
  let displayedPercent = 4;
  let targetPercent = 12;
  let activeActionLabel = "";
  let stepLabel = "";
  let successLocationLabel = "";
  let lastCreatedPath = "";
  let lastErrorMsg = "";
  let diagBtnState: "idle" | "copying" | "copied" | "failed" = "idle";
  let diagBtnFailReason = "";
  let lastResults: ConversionResult[] = [];
  let progressRaf: number | null = null;
  let autoCloseTimer: number | null = null;
  let dismissTimer: number | null = null;
  let diagResetTimer: number | null = null;
  let pulseTimer: number | null = null;
  let pulsingSlotId: string | null = null;
  let openedAtMs = 0;

  const lang = () => normalizeLanguage(prefs?.language);
  const isLinux = () => detectRuntimePlatform(engines) === "linux";

  // QuickLook thumbnail cache for current primary file
  let thumbnailPath = "";
  let thumbnailDataUrl: string | null = null;

  // 300ms drag dwell on pagination sectors
  let dwellTimer: number | null = null;
  let dwellSlotIndex = -1;
  let latchedDwellSlot = -1;
  let conversionInFlight = false;
  let receivedLiveState = false;
  let lastDragCoords: { x: number; y: number } | null = null;
  let lastAnnouncedMilestone = -1;
  let activeTargetFormat = "";
  let currentItemsCount = 0;
  let rawMode = false;
  let mergePageSizeOption: MergePageSizeOption = "ORIGINAL";
  let face: WheelFace = "formats";
  /** Group-by-type ("G"): the pill is on and the ring lists one slot per file kind. */
  let groupByTypeOn = false;
  /** Group-by-type: the kind whose own targets the ring currently lists (null = picker). */
  let activeTypeGroup: FileGroup | null = null;
  let toolGroup: ToolGroupId | null = null;
  let openOuterGroupId: ToolGroupId | null = null;
  let openOuterSlotIndex = -1;
  let activeOuterToken: string | null = null;
  let outerSubItems: OuterSubItem[] = [];
  let renderedOuterArcSignature = "";
  let lastDomPointerMoveAt = 0;
  let lastMonitorPointerMoveAt = 0;
  let lastReleaseHandledAt = 0;
  let lastMonitorPointerPos: { x: number; y: number } | null = null;
  let lastCanvasPointerPos: { x: number; y: number } | null = null;
  let lastSvgPointerDownAt = 0;
  let isHoveringControl = false;
  let isHoveringHub = false;
  let spacePreviewOpen = false;
  let spacePreviewDataUrl: string | null = null;
  let spacePreviewFile = "";
  let spacePreviewPeaks: number[] | null = null;
  let spacePreviewAudioDuration: number | null = null;
  let spacePreviewText: { text: string; truncated: boolean; bytes: number } | null = null;
  let spacePreviewTextLoading = false;
  let spacePreviewTextRequestId = 0;
  let renderedNoticeText = "";
  let spacePreviewPalette: string[] = [];
  let spacePreviewPaletteRequestId = 0;
  let spacePreviewContrastFlipped = false;
  let cropModalOpen = false;
  /** Hero Studio's panel owns the screen while open: the wheel must not auto-dismiss. */
  let heroStudioOpen = false;
  let cropRect = { x: 0.1, y: 0.1, width: 0.8, height: 0.8 };
  let cropPreviewDataUrl: string | null = null;
  let cropDraggingMode: "move" | "nw" | "ne" | "sw" | "se" | null = null;
  let cropDragStart: {
    clientX: number;
    clientY: number;
    rect: { x: number; y: number; width: number; height: number };
  } | null = null;
  let cropCaptureTarget: HTMLElement | null = null;
  let cropCapturePointerId: number | null = null;
  let renderedHubKey = "";
  let renderedSlotsSignature = "";
  const handledPointerEvents = new WeakSet<Event>();

  // Static shell DOM
  root.innerHTML = `
    <div class="wheel-stage" role="dialog" aria-label="${escapeHtml(t(lang(), "wheel.ariaLabel"))}">
      <div class="sr-only" id="wheel-live-announcer" aria-live="polite" aria-atomic="true"></div>
      <div class="wheel-shell" id="wheel-shell">
        <div class="wheel-top-bar">
          <div class="wheel-mode-pill" role="tablist" aria-label="${escapeHtml(t(lang(), "wheel.modeListLabel"))}">
            <button type="button" class="wheel-mode-btn" data-mode="convert" role="tab">
              ${UI_ICONS.convert}
            </button>
            <button type="button" class="wheel-mode-btn" data-mode="new" role="tab">
              <svg width="14" height="14" viewBox="0 0 24 24" aria-hidden="true"><path d="M12 5v14M5 12h14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>
            </button>
          </div>
          <button type="button" class="wheel-raw-toggle" id="wheel-raw-toggle" aria-pressed="false">
            <span class="wheel-raw-dot" aria-hidden="true"></span>
            <span id="wheel-raw-toggle-label">${escapeHtml(t(lang(), "wheel.mode.smart"))}</span>
            <kbd class="wheel-raw-kbd">R</kbd>
          </button>
          <button type="button" class="wheel-raw-toggle wheel-face-toggle" id="wheel-face-toggle" aria-pressed="false" style="display:none">
            <span class="wheel-face-icon" id="wheel-face-toggle-icon" aria-hidden="true">${UI_ICONS.tools}</span>
            <span id="wheel-face-toggle-label">${escapeHtml(t(lang(), "wheel.faceTools"))}</span>
            <kbd class="wheel-raw-kbd">T</kbd>
          </button>
          <button type="button" class="wheel-raw-toggle wheel-merge-size-toggle" id="wheel-merge-size-toggle" aria-pressed="false" style="display:none">
            <span id="wheel-merge-size-toggle-label">${escapeHtml(t(lang(), "wheel.mergeSize.original"))}</span>
            <kbd class="wheel-raw-kbd">A</kbd>
          </button>
          <button type="button" class="wheel-raw-toggle wheel-group-toggle" id="wheel-group-toggle" aria-pressed="false" style="display:none">
            <span id="wheel-group-toggle-label">${escapeHtml(t(lang(), "wheel.groupByType"))}</span>
            <kbd class="wheel-raw-kbd">G</kbd>
          </button>
        </div>
        <div class="wheel-group-bar" id="wheel-group-bar" style="display:none"></div>

        <div class="wheel-glass-ring" aria-hidden="true"></div>
        <div class="wheel-chromatic-rim" aria-hidden="true"></div>
        <div class="wheel-glass-layer" id="wheel-glass-layer" aria-hidden="true"></div>
        <div class="wheel-outer-arc-layer" id="wheel-outer-arc-layer" style="display:none"></div>

        <svg class="wheel-svg" id="wheel-svg" viewBox="0 0 ${WHEEL_CANVAS_SIZE} ${WHEEL_CANVAS_SIZE}" width="${WHEEL_CANVAS_SIZE}" height="${WHEEL_CANVAS_SIZE}">
          <defs>
            <linearGradient id="flip-sector-rest-grad" x1="0%" y1="0%" x2="0%" y2="100%">
              <stop offset="0%" stop-color="rgba(48, 52, 64, 0.94)" />
              <stop offset="100%" stop-color="rgba(26, 29, 38, 0.96)" />
            </linearGradient>
            <linearGradient id="flip-sector-nav-grad" x1="0%" y1="0%" x2="0%" y2="100%">
              <stop offset="0%" stop-color="rgba(54, 60, 76, 0.95)" />
              <stop offset="100%" stop-color="rgba(29, 33, 44, 0.96)" />
            </linearGradient>
            <linearGradient id="flip-sector-active-grad" x1="0%" y1="0%" x2="0%" y2="100%">
              <stop offset="0%" stop-color="rgba(68, 76, 94, 0.98)" />
              <stop offset="100%" stop-color="rgba(38, 43, 56, 0.98)" />
            </linearGradient>
            <linearGradient id="flip-progress-grad" x1="0%" y1="0%" x2="100%" y2="100%">
              <stop offset="0%" stop-color="#0a84ff" />
              <stop offset="100%" stop-color="#5ac8fa" />
            </linearGradient>
          </defs>
          <g id="wheel-sectors-layer"></g>
          <g id="wheel-progress-layer" style="display:none">
            <circle class="wheel-progress-track" cx="${WHEEL_CENTER}" cy="${WHEEL_CENTER}" r="${WHEEL_PROGRESS_RADIUS}" />
            <line class="wheel-progress-ray" id="wheel-progress-ray" x1="${WHEEL_CENTER}" y1="${WHEEL_CENTER - WHEEL_PROGRESS_RADIUS + 8}" x2="${WHEEL_CENTER}" y2="${WHEEL_CENTER - WHEEL_PROGRESS_RADIUS}" />
            <path class="wheel-progress-arc" id="wheel-progress-arc" d="" />
            <circle class="wheel-progress-tip" id="wheel-progress-tip" cx="${WHEEL_CENTER}" cy="${WHEEL_CENTER - WHEEL_PROGRESS_RADIUS}" r="4.5" />
          </g>
        </svg>

        <div class="wheel-hub-tether" id="wheel-hub-tether" aria-hidden="true"></div>
        <div class="wheel-hub" id="wheel-hub"></div>
        <div class="wheel-page-dots" id="wheel-page-dots" style="display:none"></div>
      </div>
      <div class="wheel-availability-notice" id="wheel-availability-notice" role="status" aria-live="polite" style="display:none"></div>
      <div class="wheel-space-preview" id="wheel-space-preview" style="display:none" role="dialog" aria-label="${escapeHtml(isLinux() ? t(lang(), "wheel.quickPreviewAria") : "QuickLook Preview")}"></div>
      <div class="wheel-crop-modal" id="wheel-crop-modal" style="display:none" role="dialog" aria-modal="true"></div>
      ${
        isTauriRuntime()
          ? ""
          : `<div class="wheel-preview-dock" id="wheel-preview-dock">
              <span data-preview-label>${escapeHtml(t(lang(), "wheel.previewLabel"))}</span>
              <button type="button" data-preview="image">${escapeHtml(t(lang(), "wheel.previewImage"))}</button>
              <button type="button" data-preview="pdf12">${escapeHtml(t(lang(), "wheel.previewPdf"))}</button>
              <button type="button" data-preview="new">${escapeHtml(t(lang(), "wheel.previewNew"))}</button>
              <button type="button" data-preview="settings">${escapeHtml(t(lang(), "wheel.previewSettings"))}</button>
              <button type="button" data-preview="batch">${escapeHtml(t(lang(), "wheel.previewBatch"))}</button>
            </div>`
      }
    </div>
  `;

  const stageEl = root.querySelector<HTMLElement>(".wheel-stage")!;
  const announcerEl = root.querySelector<HTMLElement>("#wheel-live-announcer")!;
  const shellEl = root.querySelector<HTMLElement>("#wheel-shell")!;
  const glassLayerEl = root.querySelector<HTMLElement>("#wheel-glass-layer")!;
  const outerArcLayerEl = root.querySelector<HTMLElement>("#wheel-outer-arc-layer")!;
  const svgEl = root.querySelector<SVGSVGElement>("#wheel-svg")!;
  const sectorsLayer = root.querySelector<SVGGElement>("#wheel-sectors-layer")!;
  const progressLayer = root.querySelector<SVGGElement>("#wheel-progress-layer")!;
  const progressArcEl = root.querySelector<SVGPathElement>("#wheel-progress-arc")!;
  const progressRayEl = root.querySelector<SVGLineElement>("#wheel-progress-ray")!;
  const progressTipEl = root.querySelector<SVGCircleElement>("#wheel-progress-tip")!;
  const hubTetherEl = root.querySelector<HTMLElement>("#wheel-hub-tether")!;
  const hubEl = root.querySelector<HTMLElement>("#wheel-hub")!;
  const pageDotsEl = root.querySelector<HTMLElement>("#wheel-page-dots")!;
  const noticeEl = root.querySelector<HTMLElement>("#wheel-availability-notice")!;
  const spacePreviewEl = root.querySelector<HTMLElement>("#wheel-space-preview")!;
  const cropModalEl = root.querySelector<HTMLElement>("#wheel-crop-modal")!;
  const topBarEl = root.querySelector<HTMLElement>(".wheel-top-bar");
  const modeButtons = Array.from(root.querySelectorAll<HTMLButtonElement>(".wheel-mode-btn"));
  const rawToggleBtn = root.querySelector<HTMLButtonElement>("#wheel-raw-toggle")!;
  const rawToggleLabelEl = root.querySelector<HTMLElement>("#wheel-raw-toggle-label")!;
  const faceToggleBtn = root.querySelector<HTMLButtonElement>("#wheel-face-toggle")!;
  const faceToggleLabelEl = root.querySelector<HTMLElement>("#wheel-face-toggle-label")!;
  const faceToggleIconEl = root.querySelector<HTMLElement>("#wheel-face-toggle-icon")!;
  const mergeSizeToggleBtn = root.querySelector<HTMLButtonElement>("#wheel-merge-size-toggle")!;
  const mergeSizeToggleLabelEl = root.querySelector<HTMLElement>(
    "#wheel-merge-size-toggle-label",
  )!;
  const groupToggleBtn = root.querySelector<HTMLButtonElement>("#wheel-group-toggle")!;
  const groupToggleLabelEl = root.querySelector<HTMLElement>("#wheel-group-toggle-label")!;
  const groupBarEl = root.querySelector<HTMLElement>("#wheel-group-bar")!;

  let sectorGroups: SVGGElement[] = [];
  let sectorBodies: Array<SVGGElement | null> = [];
  let glassPucks: HTMLElement[] = [];
  let springField: WheelSpringField = createWheelSpringField([]);
  let physicsRaf: number | null = null;
  let physicsLastTs = 0;
  let currentPointerCanvas: { x: number; y: number } | null = null;
  const prefersReducedMotion = () =>
    typeof window.matchMedia === "function" &&
    Boolean(window.matchMedia("(prefers-reduced-motion: reduce)")?.matches);

  function clearDwell(): void {
    if (dwellTimer !== null) {
      window.clearTimeout(dwellTimer);
      dwellTimer = null;
    }
    dwellSlotIndex = -1;
  }

  function announce(message: string, options: { force?: boolean } = {}): void {
    const trimmed = message.trim();
    if (!trimmed) return;
    if (announcerEl.textContent === trimmed) {
      if (!options.force) return;
      announcerEl.textContent = "";
      window.requestAnimationFrame(() => {
        if (!disposed) {
          announcerEl.textContent = trimmed;
        }
      });
      return;
    }
    announcerEl.textContent = trimmed;
  }

  function stopProgressLoop(): void {
    if (progressRaf !== null) {
      window.cancelAnimationFrame(progressRaf);
      progressRaf = null;
    }
  }

  function clearAutoClose(): void {
    if (autoCloseTimer !== null) {
      window.clearTimeout(autoCloseTimer);
      autoCloseTimer = null;
    }
  }

  function clearDismissTimer(): void {
    if (dismissTimer !== null) {
      window.clearTimeout(dismissTimer);
      dismissTimer = null;
    }
  }

  function clearDiagResetTimer(): void {
    if (diagResetTimer !== null) {
      window.clearTimeout(diagResetTimer);
      diagResetTimer = null;
    }
  }

  function clearPulseTimer(): void {
    if (pulseTimer !== null) {
      window.clearTimeout(pulseTimer);
      pulseTimer = null;
    }
    pulsingSlotId = null;
  }

  function getPreferredListForState(): string[] | undefined {
    if (!prefs || !state.family || state.family === "archive") return undefined;
    const key = state.family === "iwork" ? "document" : state.family;
    return prefs.preferredFormats[key];
  }

  /** Tools are offered only for a selection of images (the host reports which apply to every file). */
  function toolFaceAvailable(): boolean {
    return state.mode === "convert" && (state.toolActions?.length ?? 0) > 0;
  }

  function isToolsFaceActive(): boolean {
    return face === "tools" && toolFaceAvailable();
  }

  /** The selection's file-kind groups, when it is mixed (2+ kinds); otherwise null. */
  function mixedGroups(): FileGroup[] | null {
    if (state.mode !== "convert") return null;
    const groups = state.groups ?? [];
    return groups.length >= 2 ? groups : null;
  }

  function groupByTypeAvailable(): boolean {
    return mixedGroups() !== null;
  }

  function isGroupFaceActive(): boolean {
    return groupByTypeOn && groupByTypeAvailable();
  }

  /** Localized label for a kind; the payload label is the English fallback. */
  function groupLabel(group: FileGroup): string {
    const fam = group.family ?? "other";
    return t(lang(), `wheel.groupLabel.${fam}` as Parameters<typeof t>[1]);
  }

  /** Files of one kind: members are matched by family via the payload's extension list. */
  function filesOfGroup(group: FileGroup): string[] {
    const exts = new Set((group.extensions ?? []).map((e) => e.toLowerCase()));
    return state.files.filter((file) => exts.has(extLower(file)));
  }

  /** The kind currently picked (or null); a stale pick falls back to the picker. */
  function currentTypeGroup(): FileGroup | null {
    if (!activeTypeGroup) return null;
    return (mixedGroups() ?? []).find(
      (g) => g.family === activeTypeGroup!.family && g.label === activeTypeGroup!.label,
    ) ?? null;
  }

  function resetGroupFace(): void {
    groupByTypeOn = false;
    activeTypeGroup = null;
  }

  /** Picker slots: one per kind, each carrying that kind's own targets/files. */
  function buildTypeGroupItems(): WheelActionItem[] {
    const l = lang();
    return (mixedGroups() ?? []).map((group) => ({
      id: `${GROUP_BY_TYPE_TOKEN}:${group.family ?? "other"}:${group.label}`,
      label: groupLabel(group),
      subtitle: t(l, "wheel.groupSubtitle", { label: groupLabel(group), count: group.count }),
      accent: "#FF9F0A",
      iconSvg: UI_ICONS.document,
      enabled: true,
      groupTargets: group.targets,
    }));
  }

  /** A picked kind's own targets, plus an up slot back to the picker. */
  function buildTypeGroupTargetItems(group: FileGroup): WheelActionItem[] {
    const l = lang();
    const preferred = group.family === "iwork" ? "document" : group.family;
    const ordered = orderFormats(
      group.targets,
      preferred && prefs ? prefs.preferredFormats[preferred] : undefined,
    );
    return [
      ...ordered.map((fmt) => {
        const meta = getFormatMeta(fmt, l);
        return {
          id: fmt,
          label: meta.shortLabel,
          subtitle: meta.title,
          accent: meta.accent,
          iconSvg: meta.iconSvg,
          enabled: true,
          groupTargets: group.targets,
        };
      }),
      {
        id: TYPE_GROUP_UP_ITEM_ID,
        label: t(l, "wheel.backSlot"),
        subtitle: t(l, "wheel.groupByType"),
        accent: "#FF9F0A",
        iconSvg: UI_ICONS.back,
        enabled: true,
        isUp: true,
      },
    ];
  }

  /**
   * Tools face. First page: Crop / Rotate / Scale open a sub-page of presets, the rest act directly.
   * A sub-page lists the group's presets plus an "up" slot that returns to the first page.
   */
  function buildToolItems(): WheelActionItem[] {
    const l = lang();
    const leaf = (token: string): WheelActionItem => {
      if (token === WAVEFORM_PNG_TOKEN) {
        return {
          id: WAVEFORM_PNG_TOKEN,
          label: t(l, "wheel.tool.waveform_short" as Parameters<typeof t>[1]),
          subtitle: t(l, "wheel.tool.waveform"),
          accent: "#FF375F",
          iconSvg: UI_ICONS.audio,
          enabled: true,
        };
      }
      if (token === OPEN_MESH_STUDIO_TOKEN) {
        return {
          id: OPEN_MESH_STUDIO_TOKEN,
          label: t(l, "wheel.tool.mesh_studio_short" as Parameters<typeof t>[1]),
          subtitle: t(l, "wheel.tool.mesh_studio"),
          accent: "#AF52DE",
          iconSvg: UI_ICONS.mesh,
          enabled: true,
        };
      }
      if (token === HERO_RETARGET_TOKEN) {
        return {
          id: HERO_RETARGET_TOKEN,
          label: t(l, "wheel.tool.hero_retarget_short" as Parameters<typeof t>[1]),
          subtitle: t(l, "wheel.tool.hero_retarget"),
          accent: "#FF9F0A",
          iconSvg: UI_ICONS.hero,
          enabled: true,
        };
      }
      const meta = getFormatMeta(token, l);
      return {
        id: token,
        label: meta.shortLabel,
        subtitle: meta.title,
        accent: meta.accent,
        iconSvg: meta.iconSvg,
        enabled: true,
      };
    };

    const entries = buildToolEntries(state.toolActions, state.compatibleFormats, state.batchActions);
    const extras: Array<{ kind: "leaf"; token: string }> = [];
    if ((state.toolActions ?? []).includes(WAVEFORM_PNG_TOKEN)) {
      extras.push({ kind: "leaf", token: WAVEFORM_PNG_TOKEN });
    }
    if ((state.toolActions ?? []).includes(OPEN_MESH_STUDIO_TOKEN)) {
      extras.push({ kind: "leaf", token: OPEN_MESH_STUDIO_TOKEN });
    }
    if ((state.toolActions ?? []).includes(HERO_RETARGET_TOKEN)) {
      extras.push({ kind: "leaf", token: HERO_RETARGET_TOKEN });
    }
    const withExtras = [...entries, ...extras];
    const open = toolGroup
      ? withExtras.find((entry) => entry.kind === "group" && entry.id === toolGroup)
      : undefined;
    if (open && open.kind === "group") {
      return [
        ...open.tokens.map(leaf),
        {
          id: TOOLS_UP_ITEM_ID,
          label: t(l, "wheel.backSlot"),
          subtitle: t(l, "wheel.backToTools"),
          accent: "#38bdf8",
          iconSvg: UI_ICONS.back,
          enabled: true,
          isUp: true,
        },
      ];
    }

    return withExtras.map((entry): WheelActionItem => {
      if (entry.kind === "leaf") return leaf(entry.token);
      const meta = getToolGroupMeta(entry.id, l);
      return {
        id: `group:${entry.id}`,
        label: meta.shortLabel,
        subtitle: t(l, "wheel.toolGroupSubtitle", { name: meta.title }),
        accent: meta.accent,
        iconSvg: meta.iconSvg,
        enabled: true,
        groupId: entry.id,
      };
    });
  }

  function slotNavigation(slot: PaginatedSlot<WheelActionItem>): SlotNavigation | null {
    if (slot.kind === "more" || slot.kind === "back") {
      return { kind: "page", page: slot.targetPage };
    }
    if (slot.item.groupId) return { kind: "group", group: slot.item.groupId };
    if (slot.item.isUp) {
      return activeTypeGroup !== null
        ? { kind: "typeGroup", group: null }
        : { kind: "group", group: null };
    }
    if (slot.item.id.startsWith(`${GROUP_BY_TYPE_TOKEN}:`)) {
      const group = (mixedGroups() ?? []).find(
        (g) =>
          `${GROUP_BY_TYPE_TOKEN}:${g.family ?? "other"}:${g.label}` === slot.item.id,
      );
      return group ? { kind: "typeGroup", group } : null;
    }
    return null;
  }

  function buildActionItems(): WheelActionItem[] {
    const l = lang();
    if (state.mode === "new") {
      const visibleOrder = prefs?.newFileVisibleKinds ?? [];
      const orderRank = new Map<string, number>();
      visibleOrder.forEach((id, idx) => orderRank.set(id, idx));

      const sortedBuiltIns = [...builtInKinds].sort((a, b) => {
        const ra = orderRank.has(a.id) ? orderRank.get(a.id)! : 100 + a.page;
        const rb = orderRank.has(b.id) ? orderRank.get(b.id)! : 100 + b.page;
        return ra - rb;
      });

      const items: WheelActionItem[] = sortedBuiltIns.map((k) => {
        const localizedName = localizeNewKindName(l, k.id, k.name);
        const meta = getNewKindMeta(k.id, localizedName, k.extension, l);
        return {
          id: k.id,
          label: meta.shortLabel,
          subtitle:
            k.id === "clipboard"
              ? t(l, "wheel.fromClipboard")
              : t(l, "wheel.newKindSubtitle", { name: localizedName }),
          accent: meta.accent,
          iconSvg: meta.iconSvg,
          enabled: k.available,
          disabledReason: localizeDisabledReason(l, k.disabledReason),
        };
      });

      for (const tmpl of userTemplates) {
        const meta = getNewKindMeta(tmpl.id, tmpl.name, tmpl.extension);
        const templateLabel = tmpl.group ? `${tmpl.group}/${tmpl.name}` : tmpl.name;
        items.push({
          id: tmpl.id,
          label: tmpl.name,
          subtitle: t(l, "wheel.templateSubtitle", { label: templateLabel }),
          accent: meta.accent,
          iconSvg: meta.iconSvg,
          enabled: true,
        });
      }

      return items;
    }

    if (isToolsFaceActive()) return buildToolItems();

    if (isGroupFaceActive()) {
      const picked = currentTypeGroup();
      return picked ? buildTypeGroupTargetItems(picked) : buildTypeGroupItems();
    }

    const orderedFormats = orderFormats(
      state.compatibleFormats,
      getPreferredListForState(),
    );
    const allTargets = Array.from(new Set([...state.batchActions, ...orderedFormats]));

    return allTargets.map((fmt) => {
      const meta = getFormatMeta(fmt, l);
      return {
        id: fmt,
        label: meta.shortLabel,
        subtitle: meta.title,
        accent: meta.accent,
        iconSvg: meta.iconSvg,
        enabled: true,
      };
    });
  }

  function isSlotActionable(slot: PaginatedSlot<WheelActionItem> | undefined): boolean {
    if (!slot) return false;
    if (slot.kind === "more" || slot.kind === "back") return true;
    return slot.item.enabled;
  }

  function updateModePillUI(): void {
    const l = lang();
    shellEl.classList.toggle("is-drag-mode", Boolean(state.isDrag));
    stageEl.setAttribute("aria-label", t(l, "wheel.ariaLabel"));
    root.querySelector(".wheel-mode-pill")?.setAttribute("aria-label", t(l, "wheel.modeListLabel"));
    spacePreviewEl.setAttribute(
      "aria-label",
      isLinux() ? t(l, "wheel.quickPreviewAria") : "QuickLook Preview",
    );


    const previewDockEl = root.querySelector<HTMLElement>("#wheel-preview-dock");
    if (previewDockEl) {
      const lbl = previewDockEl.querySelector<HTMLElement>("[data-preview-label]");
      if (lbl) lbl.textContent = t(l, "wheel.previewLabel");
      const map: Record<string, Parameters<typeof t>[1]> = {
        image: "wheel.previewImage",
        pdf12: "wheel.previewPdf",
        new: "wheel.previewNew",
        settings: "wheel.previewSettings",
        batch: "wheel.previewBatch",
      };
      for (const [k, msgKey] of Object.entries(map)) {
        const btn = previewDockEl.querySelector<HTMLElement>(`button[data-preview="${k}"]`);
        if (btn) btn.textContent = t(l, msgKey);
      }
    }

    const convertDisabled = state.files.length === 0 && !state.isDrag;
    for (const btn of modeButtons) {
      const btnMode = btn.dataset.mode as WheelMode;
      const active = state.mode === btnMode;
      btn.setAttribute("aria-label", t(l, btnMode === "convert" ? "wheel.modeConvert" : "wheel.modeNew"));
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-selected", active ? "true" : "false");
      if (btnMode === "convert") {
        btn.disabled = false;
        btn.setAttribute("aria-disabled", convertDisabled ? "true" : "false");
        btn.title = convertDisabled
          ? t(l, "wheel.modeConvertDisabledTitle")
          : t(l, "wheel.modeConvertTitle");
      } else {
        btn.title = t(l, "wheel.modeNewTitle");
      }
    }

    const showRawToggle = state.mode === "convert";
    rawToggleBtn.style.display = showRawToggle ? "inline-flex" : "none";
    rawToggleBtn.classList.toggle("is-raw", rawMode);
    rawToggleBtn.setAttribute("aria-pressed", rawMode ? "true" : "false");
    rawToggleLabelEl.textContent = rawMode ? t(l, "wheel.mode.raw") : t(l, "wheel.mode.smart");
    rawToggleBtn.title = rawMode ? t(l, "wheel.mode.raw_tooltip") : t(l, "wheel.mode.smart_tooltip");

    // Face toggle: names the face a press leads to ("Tools" while on formats, "Formats" while on tools).
    const toolsActive = isToolsFaceActive();
    faceToggleBtn.style.display = toolFaceAvailable() ? "inline-flex" : "none";
    faceToggleBtn.classList.toggle("is-tools", toolsActive);
    faceToggleBtn.setAttribute("aria-pressed", toolsActive ? "true" : "false");
    faceToggleLabelEl.textContent = toolsActive ? t(l, "wheel.faceFormats") : t(l, "wheel.faceTools");
    faceToggleIconEl.innerHTML = toolsActive ? UI_ICONS.convert : UI_ICONS.tools;
    faceToggleBtn.title = t(l, "wheel.faceSwitchLabel");
    faceToggleBtn.setAttribute("aria-label", t(l, "wheel.faceSwitchLabel"));

    // Merge page-size pill: only for a MERGE_PDF batch. Shows the active size, `A` cycles it.
    const mergeActive = mergePdfAvailable();
    mergeSizeToggleBtn.style.display =
      state.mode === "convert" && mergeActive ? "inline-flex" : "none";
    const mergeNonOriginal = mergePageSizeOption !== "ORIGINAL";
    mergeSizeToggleBtn.classList.toggle("is-merge-size", mergeNonOriginal);
    mergeSizeToggleBtn.setAttribute("aria-pressed", mergeNonOriginal ? "true" : "false");
    mergeSizeToggleLabelEl.textContent = t(l, mergeSizeLabelKey(mergePageSizeOption));
    mergeSizeToggleBtn.title = t(l, "wheel.mergeSize.tooltip");
    mergeSizeToggleBtn.setAttribute("aria-label", t(l, "wheel.mergeSize.tooltip"));

    // Group-by-type pill: shown only for a mixed selection (2+ file kinds).
    const groupsAvailable = groupByTypeAvailable();
    groupToggleBtn.style.display = groupsAvailable ? "inline-flex" : "none";
    groupToggleBtn.classList.toggle("is-grouped", groupByTypeOn && groupsAvailable);
    groupToggleBtn.setAttribute("aria-pressed", groupByTypeOn && groupsAvailable ? "true" : "false");
    groupToggleLabelEl.textContent = t(l, "wheel.groupByType");
    groupToggleBtn.title = t(l, "wheel.groupByTypeTitle");
    updateGroupBarUI();
  }

  /** MERGE_PDF is offered only for 2+ PDFs; `A` is a no-op without it. */
  function mergePdfAvailable(): boolean {
    return state.mode === "convert" && state.batchActions.includes("MERGE_PDF");
  }

  /** ZIP is archivable when the host offers it for this selection (formats or batch actions). */
  function zipAvailable(): boolean {
    return (
      state.mode === "convert" &&
      state.files.length > 0 &&
      (state.compatibleFormats.includes("ZIP") || state.batchActions.includes("ZIP"))
    );
  }

  /** Missing optional engines that would unlock formats for this selection. */
  function activeEngineAdvice(): EngineAdvice[] {
    return (state.engineAdvice ?? []).filter(
      (a) => a && a.engine && Array.isArray(a.unlocks) && a.unlocks.length > 0,
    );
  }

  /** One advice row's localized text (same wording as before, per engine). */
  function engineAdviceRowText(advice: EngineAdvice[], item: EngineAdvice): string {
    const l = lang();
    return advice.length > 1
      ? t(l, "wheel.engineMissingMany", {
          engine: item.engine,
          count: item.unlocks.length,
          more: advice.length - 1,
        })
      : t(l, "wheel.engineMissing", {
          engine: item.engine,
          count: item.unlocks.length,
        });
  }

  /** Localized availability warning, or "" for the default drop hint / empty. */
  function availabilityAdvisoryText(): string {
    const raw = (state.availabilityMessage ?? "").trim();
    if (!raw) return "";
    const l = lang();
    if (raw === "Drop local files here" || raw === t(l, "avail.dropLocal")) return "";
    const localized = localizeAvailabilityMessage(l, state.availabilityMessage).trim();
    if (!localized || localized === t(l, "avail.dropLocal")) return "";
    return localized;
  }

  /** Dark high-contrast notice attached under the wheel (window is centred on the cursor). */
  function renderAvailabilityNotice(): void {
    const text = phase === "idle" && !closing ? availabilityAdvisoryText() : "";
    if (!text) {
      noticeEl.style.display = "none";
      noticeEl.innerHTML = "";
      noticeEl.classList.remove("is-visible");
      renderedNoticeText = "";
      return;
    }
    const display = text
      .split("\n")
      .map((ln) => ln.trim())
      .filter(Boolean)
      .join(" · ");
    noticeEl.style.display = "block";
    if (display !== renderedNoticeText) {
      renderedNoticeText = display;
      noticeEl.textContent = display;
      noticeEl.classList.remove("is-visible");
      void noticeEl.offsetWidth;
      noticeEl.classList.add("is-visible");
    }
  }

  /** Index of the amber "last used" sector on the formats face, or null. */
  function lastTargetIndex(): number | null {
    if (state.mode !== "convert" || isToolsFaceActive() || isGroupFaceActive()) return null;
    const ordered = orderFormats(
      state.compatibleFormats,
      getPreferredListForState(),
    );
    const allTargets = Array.from(new Set([...state.batchActions, ...ordered]));
    return lastTargetIndexOf(allTargets, state.lastSuccessfulTarget);
  }

  function isTextEditingTarget(target: EventTarget | null): boolean {
    if (!(target instanceof Element)) return false;
    const el = target as HTMLElement & { isContentEditable?: boolean };
    return (
      el.tagName === "INPUT" ||
      el.tagName === "TEXTAREA" ||
      el.tagName === "SELECT" ||
      Boolean(el.isContentEditable)
    );
  }

  function mergeSizeLabelKey(
    option: MergePageSizeOption,
  ):
    | "wheel.mergeSize.original"
    | "wheel.mergeSize.a4Portrait"
    | "wheel.mergeSize.a4Landscape"
    | "wheel.mergeSize.a3Portrait"
    | "wheel.mergeSize.a3Landscape" {
    switch (option) {
      case "A4_PORTRAIT":
        return "wheel.mergeSize.a4Portrait";
      case "A4_LANDSCAPE":
        return "wheel.mergeSize.a4Landscape";
      case "A3_PORTRAIT":
        return "wheel.mergeSize.a3Portrait";
      case "A3_LANDSCAPE":
        return "wheel.mergeSize.a3Landscape";
      default:
        return "wheel.mergeSize.original";
    }
  }

  /** Second-row options pill shown while the Group-by-type face is on. */
  function updateGroupBarUI(): void {
    const l = lang();
    const groups = mixedGroups();
    if (!groups || !groupByTypeOn) {
      groupBarEl.style.display = "none";
      groupBarEl.innerHTML = "";
      return;
    }
    const picked = currentTypeGroup();
    const option = (id: string, label: string, active: boolean): string =>
      `<button type="button" class="wheel-group-opt ${active ? "is-active" : ""}" data-group-id="${escapeHtml(id)}" aria-pressed="${active ? "true" : "false"}">${escapeHtml(label)}</button>`;
    groupBarEl.innerHTML = [
      option("__all__", t(l, "wheel.groupAllFiles"), picked === null),
      ...groups.map((g) =>
        option(
          `${g.family ?? "other"}:${g.label}`,
          `${groupLabel(g)} (${g.count})`,
          picked !== null && picked.family === g.family && picked.label === g.label,
        ),
      ),
    ].join("");
    groupBarEl.style.display = "inline-flex";
    for (const btn of Array.from(groupBarEl.querySelectorAll<HTMLButtonElement>(".wheel-group-opt"))) {
      btn.addEventListener("click", (ev) => {
        ev.stopPropagation();
        btn.blur();
        pickTypeGroup(btn.dataset.groupId ?? "__all__");
      });
    }
  }

  function pickTypeGroup(groupId: string): void {
    if (phase !== "idle" || !isGroupFaceActive()) return;
    activeTypeGroup =
      groupId === "__all__"
        ? null
        : (mixedGroups() ?? []).find((g) => `${g.family ?? "other"}:${g.label}` === groupId) ?? null;
    page = 0;
    activeIndex = -1;
    latchedDwellSlot = -1;
    clearDwell();
    clearOuterArc();
    void playWheelFeedback("level");
    updateModePillUI();
    renderSectors();
    renderHub();
    announce(
      activeTypeGroup !== null
        ? groupLabel(activeTypeGroup)
        : t(lang(), "wheel.groupAllFiles"),
      { force: true },
    );
  }

  function setCssVar(el: Element, name: string, value: string): void {
    const st = (el as HTMLElement | SVGElement).style as CSSStyleDeclaration | undefined;
    if (st && typeof st.setProperty === "function") {
      st.setProperty(name, value);
    }
  }

  function stopPhysicsLoop(): void {
    if (physicsRaf !== null) {
      window.cancelAnimationFrame(physicsRaf);
      physicsRaf = null;
    }
    physicsLastTs = 0;
  }

  function applySpringFrame(frame: WheelSpringStepResult): void {
    sectorGroups.forEach((group, idx) => {
      const b = frame.bubbles[idx];
      if (!b) return;
      const puck = glassPucks[idx];
      const body = sectorBodies[idx];
      const tx = `${b.tx.toFixed(2)}px`;
      const ty = `${b.ty.toFixed(2)}px`;
      const scale = b.scale.toFixed(4);
      const prox = b.prox.toFixed(3);
      const lightX = `${b.lightX.toFixed(1)}%`;
      const lightY = `${b.lightY.toFixed(1)}%`;
      const proxRimPct = `${(b.prox * 65).toFixed(1)}%`;
      const proxIconPct = `${(b.prox * 85).toFixed(1)}%`;
      const proxEarPct = `${(18 + b.prox * 28).toFixed(1)}%`;
      const proxSheenOpacity = (0.22 + b.prox * 0.78).toFixed(3);
      const targets: Element[] = puck ? [group, puck] : [group];
      for (const el of targets) {
        setCssVar(el, "--bubble-tx", tx);
        setCssVar(el, "--bubble-ty", ty);
        setCssVar(el, "--bubble-scale", scale);
        setCssVar(el, "--bubble-prox", prox);
        setCssVar(el, "--light-x", lightX);
        setCssVar(el, "--light-y", lightY);
        setCssVar(el, "--prox-rim-pct", proxRimPct);
        setCssVar(el, "--prox-icon-pct", proxIconPct);
        setCssVar(el, "--prox-ear-pct", proxEarPct);
        setCssVar(el, "--prox-sheen-opacity", proxSheenOpacity);
      }
      if (puck && !puck.classList.contains("is-pulsing")) {
        puck.style.transform = `translate3d(${tx}, ${ty}, 0) scale(${scale})`;
      }
      if (body && !group.classList.contains("is-pulsing")) {
        body.style.transform = `translate(${tx}, ${ty}) scale(${scale})`;
      }
    });
    setCssVar(hubTetherEl, "--tether-angle", `${frame.tether.angleDeg.toFixed(2)}deg`);
    hubTetherEl.style.opacity = phase === "idle" ? frame.tether.opacity.toFixed(3) : "0";
  }

  function physicsTick(now: number): void {
    if (disposed || closing || phase !== "idle") {
      stopPhysicsLoop();
      return;
    }
    const dtSec = physicsLastTs > 0 ? (now - physicsLastTs) / 1000 : 0.016;
    physicsLastTs = now;
    const res = springField.step(dtSec);
    applySpringFrame(res);
    if (res.settled) {
      stopPhysicsLoop();
    } else {
      physicsRaf = window.requestAnimationFrame(physicsTick);
    }
  }

  function schedulePhysicsLoop(): void {
    if (physicsRaf === null && !disposed && !closing && phase === "idle") {
      physicsRaf = window.requestAnimationFrame(physicsTick);
    }
  }

  function stepPhysicsImmediate(): void {
    if (prefersReducedMotion()) {
      let res = springField.step(0.032);
      for (let k = 0; k < 20 && !res.settled; k++) {
        res = springField.step(0.032);
      }
      applySpringFrame(res);
      stopPhysicsLoop();
      return;
    }
    const now = typeof performance !== "undefined" ? performance.now() : Date.now();
    const dt = resolveEventStepDt(physicsLastTs, now);
    if (dt === null) {
      // Too soon after the previous step: keep `physicsLastTs` so the elapsed time accumulates into
      // the next step instead of letting the spring outrun the clock on high-rate pointers.
      schedulePhysicsLoop();
      return;
    }
    physicsLastTs = now;
    const initial = springField.step(dt);
    applySpringFrame(initial);
    if (!initial.settled && physicsRaf === null && !disposed && !closing && phase === "idle") {
      schedulePhysicsLoop();
    }
  }

  function updateCursorProximity(canvasX: number | null, canvasY: number | null): void {
    const nextPos =
      canvasX !== null && canvasY !== null ? { x: canvasX, y: canvasY } : null;
    lastCanvasPointerPos = nextPos;
    currentPointerCanvas = nextPos;
    if (phase !== "idle") {
      springField.setPointer(null, null, -1);
      stopPhysicsLoop();
      hubTetherEl.style.opacity = "0";
      return;
    }
    springField.setPointer(canvasX, canvasY, activeIndex);
    stepPhysicsImmediate();
  }

  function renderGlassPuck(opts: {
    index: number;
    count: number;
    classes: string;
    accent?: string;
  }): string {
    const pos = getSectorCenter(opts.index, opts.count, 124);
    const accentAttr = opts.accent ? `;--sector-accent:${escapeHtml(opts.accent)}` : "";
    return `<div class="${opts.classes}" data-slot-index="${opts.index}" style="left:${pos.x.toFixed(2)}px;top:${pos.y.toFixed(2)}px${accentAttr}"></div>`;
  }

  function renderBubbleSlot(opts: {
    index: number;
    count: number;
    classes: string;
    style: string;
    attrs: string;
    icon: string;
    label: string;
    showKbd: boolean;
    includeSpec: boolean;
    earKind?: "more" | "back" | null;
    lastTargetArc?: string;
  }): string {
    const d = sectorSvgPath(opts.index, opts.count, { cornerInset: 9 });
    const pos = getSectorCenter(opts.index, opts.count, 124);
    const cx = pos.x.toFixed(2);
    const cy = pos.y.toFixed(2);
    const midDeg = (opts.index * 360) / opts.count;
    const earMarkup = opts.earKind
      ? `<g class="wheel-bubble-ear-wrap" transform="translate(${cx}, ${cy}) rotate(${(midDeg - 90).toFixed(2)})">
           <path class="wheel-bubble-ear" d="M 30.54 -12.5 C 39 -10 43 -4.5 43 0 C 43 4.5 39 10 30.54 12.5 A 33 33 0 0 0 30.54 -12.5 Z" />
           <path class="wheel-bubble-ear-chevron" d="${opts.earKind === "back" ? "M 38.2 -3 L 35 0 L 38.2 3" : "M 35 -3 L 38.2 0 L 35 3"}" />
         </g>`
      : "";
    const lastTargetMarkup = opts.lastTargetArc
      ? `<path class="wheel-last-target-arc" d="${escapeHtml(opts.lastTargetArc)}" stroke="${LAST_TARGET_ARC_COLOR}" />`
      : "";
    return `
      <g class="${opts.classes}"
         data-slot-index="${opts.index}"
         data-cx="${cx}"
         data-cy="${cy}"
         style="--bubble-cx:${cx}px;--bubble-cy:${cy}px;${opts.style}"
         ${opts.attrs}>
        <path class="wheel-sector-path" d="${d}" />
        ${lastTargetMarkup}
        <g class="wheel-bubble-body" style="transform-origin:${cx}px ${cy}px">
          ${earMarkup}
          <circle class="wheel-bubble-disc" cx="${cx}" cy="${cy}" r="33" />
          ${opts.includeSpec ? `<circle class="wheel-sector-spec" cx="${cx}" cy="${cy}" r="33" pathLength="100" />` : ""}
          <foreignObject x="${(pos.x - 35).toFixed(2)}" y="${(pos.y - 35).toFixed(2)}" width="70" height="70">
            <div class="wheel-sector-content">
              <span class="wheel-sector-icon">${opts.icon}</span>
              <span class="wheel-sector-label">${escapeHtml(opts.label)}</span>
              ${opts.showKbd ? `<span class="wheel-sector-kbd">${opts.index + 1}</span>` : ""}
            </div>
          </foreignObject>
        </g>
      </g>
    `;
  }

  function renderSectors(): void {
    const l = lang();
    const items = buildActionItems();
    currentItemsCount = items.length;
    const paginated = paginateWheelItems(items, page);
    page = paginated.page;
    totalPages = paginated.totalPages;
    slots = paginated.slots;

    // Reset active index if out of bounds
    if (activeIndex >= slots.length) {
      activeIndex = -1;
    }

    // Page dots indicator when paginated
    if (totalPages > 1) {
      pageDotsEl.style.display = "inline-flex";
      pageDotsEl.innerHTML = Array.from({ length: totalPages }, (_, idx) =>
        `<span class="wheel-page-dot ${idx === page ? "is-active" : ""}"></span>`,
      ).join("") + `<span>${page + 1}/${totalPages}</span>`;
    } else {
      pageDotsEl.style.display = "none";
      pageDotsEl.innerHTML = "";
    }

    // Empty Convert placeholder ring when 0 files or incompatible
    if (slots.length === 0) {
      renderedSlotsSignature = "";
      const placeholders = ["DOCX", "PDF", "MD", "HTML", "PNG", "JPG", "WEBP", "MP3"];
      glassLayerEl.innerHTML = placeholders
        .map((_, i) =>
          renderGlassPuck({
            index: i,
            count: placeholders.length,
            classes: "wheel-glass-puck is-disabled",
          }),
        )
        .join("");
      glassPucks = [];
      sectorsLayer.innerHTML = placeholders
        .map((label, i) =>
          renderBubbleSlot({
            index: i,
            count: placeholders.length,
            classes: "wheel-sector-group is-disabled",
            style: "",
            attrs: 'aria-hidden="true"',
            icon: getFormatMeta(label, l).iconSvg,
            label,
            showKbd: false,
            includeSpec: false,
          }),
        )
        .join("");
      sectorGroups = [];
      sectorBodies = [];
      springField = createWheelSpringField([]);
      stopPhysicsLoop();
      hubTetherEl.style.opacity = "0";
      return;
    }

    const slotSignature = JSON.stringify({
      mode: state.mode,
      lang: l,
      phase,
      page,
      totalPages,
      lastSuccessfulTarget: state.lastSuccessfulTarget ?? null,
      convertingLabel: phase === "converting" ? activeActionLabel : "",
      slots: slots.map((slot) =>
        slot.kind === "item"
          ? [
              "item",
              slot.item.id,
              slot.item.label,
              slot.item.enabled ? 1 : 0,
              slot.item.accent,
              slot.item.subtitle,
            ]
          : [slot.kind, slot.targetPage],
      ),
    });

    if (
      slotSignature === renderedSlotsSignature &&
      sectorGroups.length === slots.length &&
      glassPucks.length === slots.length &&
      sectorBodies.length === slots.length
    ) {
      updateSectorHighlightClasses();
      return;
    }

    renderedSlotsSignature = slotSignature;
    const count = slots.length;
    const lastIdx = lastTargetIndex();
    const puckMarkups: string[] = [];
    sectorsLayer.innerHTML = slots
      .map((slot, i) => {
        const navigation = slotNavigation(slot);
        const isNav = navigation !== null;
        const enabled = isSlotActionable(slot);
        const earKind: "more" | "back" | null = !navigation
          ? null
          : navigation.kind === "page"
            ? slot.kind === "back"
              ? "back"
              : "more"
            : navigation.group === null
              ? "back"
              : "more";
        const label =
          slot.kind === "more"
            ? t(l, "wheel.moreSlot")
            : slot.kind === "back"
              ? t(l, "wheel.backSlot")
              : slot.item.label;
        const icon =
          slot.kind === "more"
            ? UI_ICONS.more
            : slot.kind === "back"
              ? UI_ICONS.back
              : slot.item.iconSvg;
        const accent =
          slot.kind === "more" || slot.kind === "back"
            ? "#38bdf8"
            : slot.item.accent;
        const ariaLabel = formatSectorAriaLabel(slot, i, count, l);
        const isActive = activeIndex === i && enabled && phase === "idle";
        const isDimmed = phase === "converting" && activeActionLabel !== label;
        const isPulsing = Boolean(
          pulsingSlotId && slot.kind === "item" && slot.item.id === pulsingSlotId,
        );
        const isLastTarget =
          slot.kind === "item" && lastIdx !== null && slot.globalIndex === lastIdx;

        const classes = [
          "wheel-sector-group",
          isNav ? "is-nav" : "",
          !enabled ? "is-disabled" : "",
          isActive ? "is-active" : "",
          isDimmed ? "is-dimmed" : "",
          isPulsing ? "is-pulsing" : "",
          isLastTarget ? "is-last-target" : "",
        ]
          .filter(Boolean)
          .join(" ");

        const puckClasses = [
          "wheel-glass-puck",
          isNav ? "is-nav" : "",
          !enabled ? "is-disabled" : "",
          isActive ? "is-active" : "",
          isDimmed ? "is-dimmed" : "",
          isPulsing ? "is-pulsing" : "",
          isLastTarget ? "is-last-target" : "",
        ]
          .filter(Boolean)
          .join(" ");

        puckMarkups.push(
          renderGlassPuck({
            index: i,
            count,
            classes: puckClasses,
            accent,
          }),
        );

        return renderBubbleSlot({
          index: i,
          count,
          classes,
          style: `--sector-accent:${escapeHtml(accent)}`,
          attrs: `role="button" tabindex="${enabled ? "0" : "-1"}" aria-disabled="${enabled ? "false" : "true"}" aria-current="${isActive ? "true" : "false"}" aria-label="${escapeHtml(ariaLabel)}"${i === lastIdx ? ` data-last-target="true" title="${escapeHtml(t(l, "wheel.lastTarget", { fmt: state.lastSuccessfulTarget ?? "" }))}"` : ""}`,
          icon,
          label,
          showKbd: true,
          includeSpec: true,
          earKind,
          lastTargetArc: i === lastIdx ? lastTargetArcSvgPath(i, count) : undefined,
        });
      })
      .join("");

    glassLayerEl.innerHTML = puckMarkups.join("");
    glassPucks = Array.from(glassLayerEl.querySelectorAll<HTMLElement>(".wheel-glass-puck"));
    sectorGroups = Array.from(sectorsLayer.querySelectorAll<SVGGElement>(".wheel-sector-group"));
    sectorBodies = sectorGroups.map((g) => g.querySelector<SVGGElement>(".wheel-bubble-body"));
    const centers = slots.map((_, i) => {
      const pos = getSectorCenter(i, count, 124);
      return { cx: pos.x, cy: pos.y };
    });
    springField = createWheelSpringField(centers);
    if (phase === "idle" && lastCanvasPointerPos) {
      updateCursorProximity(lastCanvasPointerPos.x, lastCanvasPointerPos.y);
    } else if (phase === "idle" && activeIndex >= 0) {
      springField.setPointer(null, null, activeIndex);
      stepPhysicsImmediate();
    } else {
      stopPhysicsLoop();
      hubTetherEl.style.opacity = "0";
    }
  }

  function updateSectorHighlightClasses(): void {
    sectorGroups.forEach((group, idx) => {
      const slot = slots[idx];
      const enabled = isSlotActionable(slot);
      const isActive = idx === activeIndex && enabled && phase === "idle";
      const isDwelling = idx === dwellSlotIndex && dwellTimer !== null;
      const isPulsing = Boolean(
        pulsingSlotId && slot?.kind === "item" && slot.item.id === pulsingSlotId,
      );
      group.classList.toggle("is-active", isActive);
      group.classList.toggle("is-dwelling", isDwelling);
      group.classList.toggle("is-pulsing", isPulsing);
      group.setAttribute("aria-current", isActive ? "true" : "false");
      const puck = glassPucks[idx];
      if (puck) {
        puck.classList.toggle("is-active", isActive);
        puck.classList.toggle("is-dwelling", isDwelling);
        puck.classList.toggle("is-pulsing", isPulsing);
      }
    });
  }

  function updateOuterArcHighlightClasses(): void {
    const els = Array.from(
      outerArcLayerEl.querySelectorAll<HTMLElement>(".wheel-outer-sub-item[data-sub-token]"),
    );
    for (const el of els) {
      const isActive = Boolean(activeOuterToken && el.dataset.subToken === activeOuterToken);
      el.classList.toggle("is-active", isActive);
      el.setAttribute("aria-current", isActive ? "true" : "false");
    }
  }

  function clearOuterArc(): void {
    openOuterGroupId = null;
    openOuterSlotIndex = -1;
    activeOuterToken = null;
    outerSubItems = [];
    if (renderedOuterArcSignature !== "") {
      renderedOuterArcSignature = "";
      outerArcLayerEl.style.display = "none";
      outerArcLayerEl.innerHTML = "";
    }
  }

  function renderOuterArc(): void {
    if (
      phase !== "idle" ||
      !isToolsFaceActive() ||
      toolGroup !== null ||
      !openOuterGroupId ||
      openOuterSlotIndex < 0 ||
      openOuterSlotIndex >= slots.length
    ) {
      clearOuterArc();
      return;
    }

    const entries = buildToolEntries(
      state.toolActions,
      state.compatibleFormats,
      state.batchActions,
    );
    const groupEntry = entries.find(
      (entry) => entry.kind === "group" && entry.id === openOuterGroupId,
    );
    if (!groupEntry || groupEntry.kind !== "group" || groupEntry.tokens.length === 0) {
      clearOuterArc();
      return;
    }

    const l = lang();
    const tokens: string[] =
      openOuterGroupId === "crop"
        ? ["CROP_MANUAL", ...groupEntry.tokens]
        : [...groupEntry.tokens];
    const signature = JSON.stringify({
      l,
      group: openOuterGroupId,
      slot: openOuterSlotIndex,
      count: slots.length,
      tokens,
    });

    if (signature === renderedOuterArcSignature) {
      updateOuterArcHighlightClasses();
      return;
    }

    const parentMidDeg = (openOuterSlotIndex * 360) / slots.length;
    const n = tokens.length;
    outerSubItems = tokens.map((token, i) => {
      const angleDeg = parentMidDeg + (i - (n - 1) / 2) * OUTER_ARC_STEP_DEG;
      const rawPt = polarToCartesian(OUTER_ARC_RADIUS, angleDeg);
      const meta = getFormatMeta(token, l);
      const width = estimateOuterPillWidth(meta.shortLabel);
      const halfW = width / 2;
      const marginX = Math.ceil(halfW * 1.08 + 6);
      const x = Math.max(marginX, Math.min(WHEEL_CANVAS_SIZE - marginX, rawPt.x));
      // Keep top-bar band (top: 6px, height: 26px -> bottom 32px) and inner ring (top ~63px) clear
      // even under 1.08 hover scale.
      const overlapsTopBar = x + halfW > 40 && x - halfW < WHEEL_CANVAS_SIZE - 40;
      const minY = overlapsTopBar ? 48 : 22;
      const y = Math.max(minY, Math.min(WHEEL_CANVAS_SIZE - 22, rawPt.y));
      return {
        token,
        label: meta.shortLabel,
        subtitle: meta.title,
        accent: meta.accent,
        iconSvg: meta.iconSvg,
        x,
        y,
        width,
        height: OUTER_PILL_HEIGHT,
        angleDeg,
      };
    });

    renderedOuterArcSignature = signature;
    outerArcLayerEl.innerHTML = outerSubItems
      .map((item) => {
        const isActive = activeOuterToken === item.token;
        return `
          <button type="button"
                  class="wheel-outer-sub-item ${isActive ? "is-active" : ""}"
                  data-sub-token="${escapeHtml(item.token)}"
                  style="left:${item.x.toFixed(2)}px;top:${item.y.toFixed(2)}px;--sector-accent:${escapeHtml(item.accent)}"
                  aria-label="${escapeHtml(item.subtitle)}"
                  aria-current="${isActive ? "true" : "false"}"
                  title="${escapeHtml(item.subtitle)}">
            <span class="wheel-outer-sub-icon">${item.iconSvg}</span>
            <span class="wheel-outer-sub-label">${escapeHtml(item.label)}</span>
          </button>
        `;
      })
      .join("");
    outerArcLayerEl.style.display = "block";
  }

  function hitOuterSubItem(px: number, py: number): OuterSubItem | null {
    if (
      phase !== "idle" ||
      !isToolsFaceActive() ||
      toolGroup !== null ||
      !openOuterGroupId ||
      outerSubItems.length === 0
    ) {
      return null;
    }

    let bestItem: OuterSubItem | null = null;
    let bestDist = Infinity;
    for (const item of outerSubItems) {
      const capsuleDist = outerCapsuleDistance(px, py, item);
      if (capsuleDist <= OUTER_PILL_HIT_PAD && capsuleDist < bestDist) {
        bestDist = capsuleDist;
        bestItem = item;
      }
    }
    if (bestItem) return bestItem;

    const r = Math.hypot(px - WHEEL_CENTER, py - WHEEL_CENTER);
    if (r < OUTER_ARC_INNER_R || r > OUTER_ARC_OUTER_R) return null;
    const deg = ((Math.atan2(py - WHEEL_CENTER, px - WHEEL_CENTER) * 180) / Math.PI + 90 + 360) % 360;
    let bestAng = Infinity;
    for (const item of outerSubItems) {
      const ang = shortestAngularDistanceDeg(deg, item.angleDeg);
      if (ang <= OUTER_ARC_STEP_DEG * 0.65 && ang < bestAng) {
        bestAng = ang;
        bestItem = item;
      }
    }
    return bestItem;
  }

  function isInOpenOuterCorridor(px: number, py: number): boolean {
    if (!openOuterGroupId || outerSubItems.length === 0) return false;
    for (const item of outerSubItems) {
      if (outerCapsuleDistance(px, py, item) <= 12) return true;
    }
    const r = Math.hypot(px - WHEEL_CENTER, py - WHEEL_CENTER);
    if (r < OUTER_ARC_INNER_R || r > OUTER_ARC_OUTER_R) return false;
    const deg = ((Math.atan2(py - WHEEL_CENTER, px - WHEEL_CENTER) * 180) / Math.PI + 90 + 360) % 360;
    return outerSubItems.some(
      (item) => shortestAngularDistanceDeg(deg, item.angleDeg) <= OUTER_ARC_STEP_DEG * 0.85,
    );
  }

  function setActiveOuterToken(nextToken: string | null): void {
    if (phase !== "idle") return;
    if (nextToken === activeOuterToken) return;
    activeOuterToken = nextToken;
    if (nextToken) {
      const item = outerSubItems.find((i) => i.token === nextToken);
      if (item) {
        void playWheelFeedback("tick");
        announce(item.subtitle);
      }
    }
    updateOuterArcHighlightClasses();
    renderHub();
  }

  function renderHub(): void {
    renderAvailabilityNotice();
    const l = lang();
    const fileCount = state.files.length;
    const toolsAvail = toolFaceAvailable();
    hubEl.classList.toggle("is-error-hub", phase === "error");
    hubEl.classList.toggle(
      "has-face-pill",
      phase === "idle" && state.mode === "convert" && fileCount > 0 && toolsAvail,
    );
    const primaryName =
      fileCount === 0
        ? ""
        : fileCount === 1
          ? basename(state.files[0])
          : t(l, "wheel.filesCount", { count: fileCount });

    if (phase === "converting") {
      renderedHubKey = "";
      const shownPct = Math.max(1, Math.min(99, Math.round(displayedPercent)));
      hubEl.innerHTML = `
        <div class="wheel-hub-pct" id="wheel-hub-pct">${shownPct}%</div>
        <div class="wheel-hub-title" title="${escapeHtml(primaryName)}">${escapeHtml(primaryName || t(l, "wheel.converting"))}</div>
        <div class="wheel-hub-subtitle" id="wheel-hub-step">${escapeHtml(stepLabel || `→ ${activeActionLabel}`)}</div>
        <div class="wheel-hub-actions">
          <button type="button" class="wheel-hub-pill-btn is-danger" id="hub-cancel-btn">${escapeHtml(t(l, "common.cancel"))}</button>
        </div>
      `;
      hubEl.querySelector("#hub-cancel-btn")?.addEventListener("click", (e) => {
        e.stopPropagation();
        void cancelConversion();
      });
      return;
    }

    if (phase === "success") {
      renderedHubKey = "";
      const successSubtitle = successLocationLabel
        ? `${t(l, "wheel.completed")} · ${successLocationLabel}`
        : t(l, "wheel.completed");
      const successTitleAttr = lastCreatedPath
        ? ` title="${escapeHtml(lastCreatedPath)}"`
        : "";
      hubEl.innerHTML = `
        <svg class="wheel-check-svg" viewBox="0 0 36 36" aria-hidden="true">
          <circle class="wheel-check-circle" cx="18" cy="18" r="16" />
          <path class="wheel-check-mark" d="M10.5 18.5l5 5 10-10.5" />
        </svg>
        <div class="wheel-hub-title">${escapeHtml(activeActionLabel || t(l, "wheel.done"))}</div>
        <div class="wheel-hub-subtitle is-success"${successTitleAttr}>${escapeHtml(successSubtitle)}</div>
      `;
      return;
    }

    if (phase === "error") {
      renderedHubKey = "";
      const failTitle =
        state.mode === "new" ? t(l, "wheel.creationFailed") : t(l, "wheel.conversionFailed");
      const canOpenBatch = state.mode === "convert" && state.files.length > 0;
      const diagBtnLabel =
        diagBtnState === "copying"
          ? t(l, "common.copying")
          : diagBtnState === "copied"
            ? t(l, "common.copied")
            : diagBtnState === "failed"
              ? t(l, "common.copyFailed")
              : t(l, "common.copyDiagnostics");
      const diagBtnTitle =
        diagBtnState === "copied"
          ? t(l, "wheel.copyDiagSuccessTitle")
          : diagBtnState === "failed"
            ? diagBtnFailReason || t(l, "wheel.copyDiagFailTitle")
            : t(l, "wheel.copyDiagTitle");
      hubEl.innerHTML = `
        <div class="wheel-hub-title">${escapeHtml(failTitle)}</div>
        <div class="wheel-hub-subtitle is-error" title="${escapeHtml(lastErrorMsg)}">${escapeHtml(lastErrorMsg || t(l, "wheel.genericError"))}</div>
        <div class="wheel-hub-actions is-error-actions">
          <button type="button" class="wheel-hub-pill-btn is-diag-btn" id="hub-copy-diag" title="${escapeHtml(diagBtnTitle)}" ${diagBtnState === "copying" ? "disabled" : ""}>${escapeHtml(diagBtnLabel)}</button>
          <div class="wheel-hub-error-row">
            ${canOpenBatch ? `<button type="button" class="wheel-hub-pill-btn" id="hub-batch-details" title="${escapeHtml(t(l, "wheel.openBatchDetailsTitle"))}">${escapeHtml(t(l, "common.details"))}</button>` : ""}
            <button type="button" class="wheel-hub-pill-btn" id="hub-dismiss-btn">${escapeHtml(t(l, "common.close"))}</button>
          </div>
        </div>
      `;
      hubEl.querySelector("#hub-batch-details")?.addEventListener("click", (e) => {
        e.stopPropagation();
        void openBatchWithFiles(state.files, lastResults).then(() => {
          if (isTauriRuntime() && !disposed) requestDismiss("open-batch-details");
        });
      });
      hubEl.querySelector("#hub-copy-diag")?.addEventListener("click", async (e) => {
        e.stopPropagation();
        diagBtnState = "copying";
        diagBtnFailReason = "";
        renderHub();
        clearDiagResetTimer();
        try {
          const res = await copyDiagnosticsToClipboard();
          if (disposed || phase !== "error") return;
          if (res.ok) {
            diagBtnState = "copied";
            diagBtnFailReason = "";
          } else {
            diagBtnState = "failed";
            diagBtnFailReason = res.error || "";
          }
          renderHub();
          diagResetTimer = window.setTimeout(() => {
            diagResetTimer = null;
            if (!disposed && phase === "error") {
              diagBtnState = "idle";
              diagBtnFailReason = "";
              renderHub();
            }
          }, 2000);
        } catch (err) {
          if (disposed || phase !== "error") return;
          diagBtnState = "failed";
          diagBtnFailReason = formatError(err);
          renderHub();
          diagResetTimer = window.setTimeout(() => {
            diagResetTimer = null;
            if (!disposed && phase === "error") {
              diagBtnState = "idle";
              diagBtnFailReason = "";
              renderHub();
            }
          }, 2000);
        }
      });
      hubEl.querySelector("#hub-dismiss-btn")?.addEventListener("click", (e) => {
        e.stopPropagation();
        requestDismiss("error-dismiss");
      });
      return;
    }

    // Idle / Drag state
    const hoveredSlot = activeIndex >= 0 ? slots[activeIndex] : undefined;

    if (state.mode === "new") {
      const folderLabel = basename(state.targetFolder || "Desktop");
      let subtitle = t(l, "wheel.escToCancel");
      let subClass = "is-muted";
      if (hoveredSlot) {
        if (hoveredSlot.kind === "more") {
          subtitle = t(l, "wheel.moreTemplates");
          subClass = "";
        } else if (hoveredSlot.kind === "back") {
          subtitle = t(l, "wheel.prevItems");
          subClass = "";
        } else if (!hoveredSlot.item.enabled) {
          subtitle = hoveredSlot.item.disabledReason ?? t(l, "wheel.unavailable");
          subClass = "is-error";
        } else {
          subtitle = hoveredSlot.item.subtitle;
          subClass = "";
        }
      }
      const nextHubKey = `idle:new:${l}:${state.targetFolder}`;
      const existingTitle = hubEl.querySelector<HTMLElement>(".wheel-hub-title");
      const existingSubtitle = hubEl.querySelector<HTMLElement>(".wheel-hub-subtitle");
      if (renderedHubKey === nextHubKey && existingTitle && existingSubtitle) {
        existingTitle.textContent = folderLabel;
        existingTitle.title = state.targetFolder;
        existingSubtitle.textContent = subtitle;
        existingSubtitle.title = subtitle;
        existingSubtitle.className = subClass ? `wheel-hub-subtitle ${subClass}` : "wheel-hub-subtitle";
        return;
      }
      renderedHubKey = nextHubKey;
      hubEl.innerHTML = `
        <div class="wheel-hub-thumb-wrap">
          <div class="wheel-hub-thumb-fallback">${UI_ICONS.folder}</div>
        </div>
        <div class="wheel-hub-title" title="${escapeHtml(state.targetFolder)}">${escapeHtml(folderLabel)}</div>
        <div class="wheel-hub-subtitle ${subClass}" title="${escapeHtml(subtitle)}">${escapeHtml(subtitle)}</div>
      `;
      return;
    }

    // Convert mode hub
    if (fileCount === 0) {
      const emptyTitle = t(l, "wheel.dropFilesHere");
      const emptySub = t(l, "wheel.escToCancel");
      const nextHubKey = `idle:empty:${l}`;
      const existingTitle = hubEl.querySelector<HTMLElement>(".wheel-hub-title");
      const existingSubtitle = hubEl.querySelector<HTMLElement>(".wheel-hub-subtitle");
      if (renderedHubKey === nextHubKey && existingTitle && existingSubtitle) {
        existingTitle.textContent = emptyTitle;
        existingSubtitle.textContent = emptySub;
        existingSubtitle.className = "wheel-hub-subtitle is-muted";
        return;
      }
      renderedHubKey = nextHubKey;
      hubEl.innerHTML = `
        <div class="wheel-hub-thumb-wrap">
          <div class="wheel-hub-thumb-fallback">${UI_ICONS.drop}</div>
        </div>
        <div class="wheel-hub-title">${escapeHtml(emptyTitle)}</div>
        <div class="wheel-hub-subtitle is-muted">${escapeHtml(emptySub)}</div>
      `;
      return;
    }

    const toolsActive = isToolsFaceActive();
    const activeOuterItem = activeOuterToken
      ? outerSubItems.find((item) => item.token === activeOuterToken)
      : undefined;

    let subtitle = t(l, "wheel.escToCancel");
    let subtitleTitle = "";
    let subClass = "is-muted";
    let hoveredActionToken: string | null = null;
    let hoveredActionTitle = "";

    if (state.compatibleFormats.length === 0 && state.batchActions.length === 0) {
      // The full warning is rendered by the dark notice near the cursor; keep the hub terse.
      subtitleTitle = availabilityAdvisoryText();
      subtitle = t(l, "wheel.noCommonFormat");
      subClass = "is-error";
    } else if (activeOuterItem) {
      hoveredActionToken = activeOuterItem.token;
      hoveredActionTitle = activeOuterItem.subtitle;
      subtitle = activeOuterItem.subtitle;
      subClass = "";
    } else if (hoveredSlot) {
      if (hoveredSlot.kind === "more") {
        subtitle = t(l, "wheel.nextFormats");
        subClass = "";
      } else if (hoveredSlot.kind === "back") {
        subtitle = t(l, "wheel.prevFormats");
        subClass = "";
      } else if (!hoveredSlot.item.enabled) {
        subtitle = hoveredSlot.item.disabledReason ?? t(l, "wheel.unavailable");
        subClass = "is-error";
      } else {
        hoveredActionToken = hoveredSlot.item.id;
        hoveredActionTitle = hoveredSlot.item.subtitle;
        subtitle = hoveredSlot.item.subtitle;
        subClass = "";
      }
    } else if (rawMode) {
      subtitle = t(l, "wheel.mode.raw");
      subClass = "is-raw-hint";
    }

    if (hoveredActionToken && state.imageWidth && state.imageHeight) {
      const scaled = computeScaledDimensions(
        state.imageWidth,
        state.imageHeight,
        hoveredActionToken,
      );
      if (scaled) {
        subtitle = `${state.imageWidth}×${state.imageHeight} → ${scaled.width}×${scaled.height}`;
        subtitleTitle = hoveredActionTitle ? `${hoveredActionTitle} (${subtitle})` : subtitle;
        subClass = "is-dims";
      }
    }

    const adviceList = activeEngineAdvice();
    const adviceKey = adviceList.map((a) => `${a.engine}:${a.unlocks.length}`).join("|");

    const thumbVisual = thumbnailDataUrl
      ? `<img class="wheel-hub-thumb" src="${escapeHtml(thumbnailDataUrl)}" alt="" />`
      : `<div class="wheel-hub-thumb-fallback">${UI_ICONS.document}</div>`;

    const showMultiBtn =
      state.compatibleFormats.length > 0 || state.batchActions.length > 0;

    const nextHubKey = `idle:convert:${l}:${fileCount}:${state.files[0] ?? ""}:${thumbnailDataUrl ?? ""}:${showMultiBtn ? 1 : 0}:${toolsAvail ? 1 : 0}:${adviceKey}`;
    const existingTitle = hubEl.querySelector<HTMLElement>(".wheel-hub-title");
    const existingSubtitle = hubEl.querySelector<HTMLElement>(".wheel-hub-subtitle");
    if (renderedHubKey === nextHubKey && existingTitle && existingSubtitle) {
      existingTitle.textContent = primaryName;
      existingTitle.title = state.files.join("\n");
      existingSubtitle.textContent = subtitle;
      existingSubtitle.title = subtitleTitle || subtitle;
      existingSubtitle.className = subClass ? `wheel-hub-subtitle ${subClass}` : "wheel-hub-subtitle";
      const formatsOpt = hubEl.querySelector<HTMLElement>('[data-hub-face="formats"]');
      const toolsOpt = hubEl.querySelector<HTMLElement>('[data-hub-face="tools"]');
      formatsOpt?.classList.toggle("is-active", !toolsActive);
      toolsOpt?.classList.toggle("is-active", toolsActive);
      return;
    }
    renderedHubKey = nextHubKey;

    hubEl.innerHTML = `
      <div class="wheel-hub-thumb-wrap">
        ${fileCount > 1 ? '<div class="wheel-hub-thumb-stack"></div>' : ""}
        ${thumbVisual}
        ${fileCount > 1 ? `<span class="wheel-hub-count-badge">×${fileCount}</span>` : ""}
      </div>
      <div class="wheel-hub-title" title="${escapeHtml(state.files.join("\n"))}">${escapeHtml(primaryName)}</div>
      <div class="wheel-hub-subtitle ${subClass}" title="${escapeHtml(subtitleTitle || subtitle)}">${escapeHtml(subtitle)}</div>
      ${
        adviceList.length > 0
          ? `<div class="wheel-hub-advice-list">${adviceList
              .map((item) => {
                const rowText = engineAdviceRowText(adviceList, item);
                const openLabel = t(l, "wheel.engineAdviceOpen");
                const dismissLabel = t(l, "wheel.engineAdviceDismiss");
                return `<div class="wheel-hub-advice wheel-engine-advice" data-engine="${escapeHtml(item.engine)}">
                          <button type="button" class="wheel-engine-advice-open" title="${escapeHtml(openLabel)}" aria-label="${escapeHtml(`${openLabel}: ${rowText}`)}">${escapeHtml(rowText)}</button>
                          <button type="button" class="wheel-engine-advice-dismiss" aria-label="${escapeHtml(dismissLabel)}" title="${escapeHtml(dismissLabel)}">×</button>
                        </div>`;
              })
              .join("")}</div>`
          : ""
      }
      ${
        showMultiBtn || toolsAvail
          ? `<div class="wheel-hub-actions">
               ${showMultiBtn ? `<button type="button" class="wheel-hub-pill-btn" id="hub-multi-btn" title="${escapeHtml(t(l, "wheel.multiBtnTitle"))}">${escapeHtml(t(l, "wheel.multiBtn"))}</button>` : ""}
               ${
                 toolsAvail
                   ? `<button type="button" class="wheel-hub-face-pill" data-hub-face-toggle aria-label="${escapeHtml(t(l, "wheel.faceSwitchLabel"))}" title="${escapeHtml(t(l, "wheel.faceSwitchLabel"))}">
                        <span class="wheel-hub-face-opt ${!toolsActive ? "is-active" : ""}" data-hub-face="formats">${escapeHtml(t(l, "wheel.faceFormats"))}</span>
                        <span class="wheel-hub-face-sep" aria-hidden="true">·</span>
                        <span class="wheel-hub-face-opt ${toolsActive ? "is-active" : ""}" data-hub-face="tools">${escapeHtml(t(l, "wheel.faceTools"))}</span>
                      </button>`
                   : ""
               }
             </div>`
          : ""
      }
    `;

    hubEl.querySelector<HTMLButtonElement>("#hub-multi-btn")?.addEventListener("click", (e) => {
      e.stopPropagation();
      (e.currentTarget as HTMLButtonElement).blur();
      void openBatchWithFiles(state.files).then(() => {
        if (isTauriRuntime() && !disposed) requestDismiss("open-batch");
      });
    });

    hubEl.querySelector<HTMLButtonElement>("[data-hub-face-toggle]")?.addEventListener("click", (e) => {
      e.stopPropagation();
      (e.currentTarget as HTMLButtonElement).blur();
      toggleFace();
    });

    for (const row of Array.from(hubEl.querySelectorAll<HTMLElement>(".wheel-engine-advice"))) {
      const engine = row.dataset.engine ?? "";
      row
        .querySelector<HTMLButtonElement>(".wheel-engine-advice-open")
        ?.addEventListener("click", (e) => {
          e.stopPropagation();
          void openSettingsTab("engines").then(() => {
            if (isTauriRuntime() && !disposed) {
              requestDismiss("open-settings");
            }
          });
          if (!isTauriRuntime()) {
            requestDismiss("open-settings");
          }
        });
      row
        .querySelector<HTMLButtonElement>(".wheel-engine-advice-dismiss")
        ?.addEventListener("click", (e) => {
          e.stopPropagation();
          if (!engine) return;
          void dismissEngineAdvice(engine)
            .then((updatedPrefs) => {
              if (disposed) return;
              if (updatedPrefs) prefs = updatedPrefs;
              state = {
                ...state,
                engineAdvice: activeEngineAdvice().filter((a) => a.engine !== engine),
              };
              renderHub();
            })
            .catch(() => {});
        });
    }
  }

  async function refreshThumbnail(): Promise<void> {
    if (state.files.length === 0) {
      thumbnailPath = "";
      thumbnailDataUrl = null;
      renderHub();
      return;
    }
    const first = state.files[0];
    if (first === thumbnailPath && thumbnailDataUrl) return;
    thumbnailPath = first;
    thumbnailDataUrl = null;
    const res = await getThumbnail(first, 128);
    if (disposed || state.files[0] !== first) return;
    if (res.ok && res.pngBase64) {
      const mime = res.pngBase64.startsWith("PHN2Zy")
        ? "image/svg+xml"
        : "image/png";
      thumbnailDataUrl = `data:${mime};base64,${res.pngBase64}`;
      renderHub();
    }
  }

  function setActiveIndex(nextIndex: number, options: { skipStep?: boolean } = {}): void {
    if (phase !== "idle") return;
    const bounded = nextIndex >= 0 && nextIndex < slots.length ? nextIndex : -1;
    if (bounded === activeIndex) return;

    activeIndex = bounded;
    if (!options.skipStep) {
      springField.setPointer(
        currentPointerCanvas?.x ?? null,
        currentPointerCanvas?.y ?? null,
        activeIndex,
      );
      stepPhysicsImmediate();
    }

    if (bounded !== latchedDwellSlot) {
      latchedDwellSlot = -1;
    }

    clearDwell();

    const slot = bounded >= 0 ? slots[bounded] : undefined;
    if (slot) {
      announce(formatSectorAriaLabel(slot, bounded, slots.length, lang()));
    }
    if (
      isToolsFaceActive() &&
      toolGroup === null &&
      slot?.kind === "item" &&
      slot.item.groupId
    ) {
      openOuterGroupId = slot.item.groupId;
      openOuterSlotIndex = bounded;
      activeOuterToken = null;
      renderOuterArc();
    } else if (openOuterGroupId !== null) {
      clearOuterArc();
    }
    if (slot && isSlotActionable(slot)) {
      void playWheelFeedback("tick");
      const navigation = slotNavigation(slot);
      if (
        navigation &&
        (state.isDrag || isDragHovering) &&
        latchedDwellSlot !== bounded
      ) {
        dwellSlotIndex = bounded;
        dwellTimer = window.setTimeout(() => {
          if (disposed || phase !== "idle" || activeIndex !== dwellSlotIndex) return;
          latchedDwellSlot = dwellSlotIndex;
          followNavigation(navigation);
        }, DRAG_DWELL_MS);
      }
    }

    updateSectorHighlightClasses();
    renderHub();
  }

  function updateProgressVisuals(): void {
    const pct = Math.max(0.8, Math.min(99.9, displayedPercent));
    progressArcEl.setAttribute("d", progressArcSvgPath(pct, WHEEL_PROGRESS_RADIUS));
    const tip = progressTipPoint(pct, WHEEL_PROGRESS_RADIUS);
    progressTipEl.setAttribute("cx", tip.x.toFixed(2));
    progressTipEl.setAttribute("cy", tip.y.toFixed(2));
    const ray = progressRaySegment(pct, 60, WHEEL_PROGRESS_RADIUS);
    progressRayEl.setAttribute("x1", ray.x1.toFixed(2));
    progressRayEl.setAttribute("y1", ray.y1.toFixed(2));
    progressRayEl.setAttribute("x2", ray.x2.toFixed(2));
    progressRayEl.setAttribute("y2", ray.y2.toFixed(2));
  }

  function startConversionVisual(formatLabel: string): void {
    closeSpacePreview();
    closeCropModal();
    clearDwell();
    clearOuterArc();
    clearAutoClose();
    stopProgressLoop();
    stopPhysicsLoop();
    lastCanvasPointerPos = null;
    currentPointerCanvas = null;
    springField.snapToRest();
    hubTetherEl.style.opacity = "0";
    phase = "converting";
    activeActionLabel = formatLabel;
    activeTargetFormat = formatLabel;
    successLocationLabel = "";
    lastCreatedPath = "";
    lastAnnouncedMilestone = 0;
    stepLabel = `→ ${formatLabel}`;
    displayedPercent = 5;
    targetPercent = 14;

    progressLayer.style.display = "block";
    progressArcEl.classList.remove("is-success", "is-error");
    progressTipEl.style.display = "block";
    progressRayEl.style.display = "block";
    renderSectors();
    updateProgressVisuals();
    renderHub();
    announce(formatProgressMilestoneAnnouncement(formatLabel, 0, lang()), { force: true });

    const tick = () => {
      if (disposed || phase !== "converting") return;
      if (displayedPercent < targetPercent) {
        displayedPercent = Math.min(
          targetPercent,
          displayedPercent + Math.max(0.6, (targetPercent - displayedPercent) * 0.22),
        );
      } else if (displayedPercent < 88) {
        displayedPercent += (88 - displayedPercent) * 0.018;
      }
      updateProgressVisuals();
      const pctEl = hubEl.querySelector<HTMLElement>("#wheel-hub-pct");
      const stepEl = hubEl.querySelector<HTMLElement>("#wheel-hub-step");
      if (pctEl) {
        pctEl.textContent = `${Math.max(1, Math.min(99, Math.round(displayedPercent)))}%`;
      }
      if (stepEl && stepLabel) {
        stepEl.textContent = stepLabel;
      }
      progressRaf = window.requestAnimationFrame(tick);
    };
    progressRaf = window.requestAnimationFrame(tick);
  }

  function handleConversionComplete(payload: ConversionCompletePayload): void {
    conversionInFlight = false;
    stopProgressLoop();
    lastResults = payload.results ?? [];
    const failedUnit = lastResults.find((r) => Boolean(r.error));
    const ok = payload.success && !payload.error && !failedUnit;

    displayedPercent = 100;
    targetPercent = 100;
    progressLayer.style.display = "block";
    progressArcEl.setAttribute("d", progressArcSvgPath(99.9, WHEEL_PROGRESS_RADIUS));
    progressTipEl.style.display = "none";
    progressRayEl.style.display = "none";

    if (ok) {
      phase = "success";
      progressArcEl.classList.add("is-success");
      progressArcEl.classList.remove("is-error");
      void playWheelFeedback("success");
      renderHub();
      announce(
        formatCompletionAnnouncement({
          ok: true,
          succeeded: lastResults.length || state.files.length || 1,
          outputFormat: activeTargetFormat || activeActionLabel,
          lang: lang(),
        }),
        { force: true },
      );
      clearAutoClose();
      autoCloseTimer = window.setTimeout(() => {
        if (!disposed) requestDismiss("conversion-completed");
      }, 560);
    } else {
      phase = "error";
      progressArcEl.classList.add("is-error");
      progressArcEl.classList.remove("is-success");
      lastErrorMsg =
        payload.error || failedUnit?.error || t(lang(), "wheel.oneOrMoreFailed");
      const canceled = /cancel/i.test(lastErrorMsg);
      const failedCount = lastResults.filter((r) => Boolean(r.error)).length || 1;
      void playWheelFeedback("error");
      shellEl.classList.remove("is-error-shake");
      void shellEl.offsetWidth;
      shellEl.classList.add("is-error-shake");
      renderHub();
      announce(
        formatCompletionAnnouncement({
          ok: false,
          canceled,
          failed: failedCount,
          errorMessage: lastErrorMsg,
          lang: lang(),
        }),
        { force: true },
      );
    }
  }

  function getPhase(): WheelPhase {
    return phase;
  }

  function isPointerInCenterHub(): boolean {
    if (activeIndex >= 0) return false;
    if (isHoveringHub) return true;
    if (!lastCanvasPointerPos) return false;
    return (
      Math.hypot(lastCanvasPointerPos.x - WHEEL_CENTER, lastCanvasPointerPos.y - WHEEL_CENTER) <= 72
    );
  }

  function renderPaletteProbeHtml(l: string): string {
    const palette = spacePreviewPalette;
    if (palette.length === 0) return "";
    const pair = suggestedTextBackgroundPair(palette);
    if (!pair) return "";
    const textColor = spacePreviewContrastFlipped ? pair.background : pair.text;
    const bgColor = spacePreviewContrastFlipped ? pair.text : pair.background;
    const ratio = contrastRatio(textColor, bgColor);
    const grade = wcagGrade(ratio);
    const ratioText = t(l, "wheel.contrastProbe.ratio", {
      ratio: ratio.toFixed(2),
      grade: grade.label,
    });
    const swatches = palette
      .map((hex) => {
        const ink = readableTextColor(hex);
        return `<span class="wheel-palette-swatch" style="background:${escapeHtml(hex)};color:${ink}" title="${escapeHtml(hex)}">${escapeHtml(hex)}</span>`;
      })
      .join("");
    return `
      <div class="wheel-palette-probe" data-palette-probe>
        <div class="wheel-palette-strip" role="list" aria-label="${escapeHtml(t(l, "wheel.contrastProbe.title"))}">${swatches}</div>
        <div class="wheel-contrast-probe" style="background:${escapeHtml(bgColor)};color:${escapeHtml(textColor)}">
          <span class="wheel-contrast-probe-aa" aria-hidden="true">Aa</span>
          <span class="wheel-contrast-probe-ratio">${escapeHtml(ratioText)}</span>
          <span class="wheel-contrast-badge wheel-contrast-badge--${grade.grade.toLowerCase()}">${escapeHtml(grade.label)}</span>
        </div>
        <div class="wheel-contrast-probe-actions">
          <button type="button" class="wheel-contrast-probe-btn" data-contrast-copy title="${escapeHtml(textColor)}">${escapeHtml(t(l, "wheel.contrastProbe.copyHex"))} ${escapeHtml(textColor)}</button>
          <button type="button" class="wheel-contrast-probe-btn" data-contrast-swap>${escapeHtml(t(l, "wheel.contrastProbe.swap"))}</button>
        </div>
      </div>
    `;
  }

  function bindSpacePreviewProbeActions(): void {
    const copyBtn = spacePreviewEl.querySelector<HTMLButtonElement>("[data-contrast-copy]");
    const swapBtn = spacePreviewEl.querySelector<HTMLButtonElement>("[data-contrast-swap]");
    copyBtn?.addEventListener("click", (ev) => {
      ev.stopPropagation();
      const hex = normalizeHexColor(copyBtn.title);
      if (!hex) return;
      copyBtn.title = hex;
      void copyTextWithFallback(hex).catch(() => {});
    });
    swapBtn?.addEventListener("click", (ev) => {
      ev.stopPropagation();
      swapBtn.blur();
      spacePreviewContrastFlipped = !spacePreviewContrastFlipped;
      renderSpacePreview();
    });
  }

  function loadSpacePreviewPalette(): void {
    const file = spacePreviewFile;
    const requestId = ++spacePreviewPaletteRequestId;
    spacePreviewPalette = [];
    spacePreviewContrastFlipped = false;
    if (!spacePreviewDataUrl) return;
    const img = new Image();
    img.onload = () => {
      if (disposed || !spacePreviewOpen || spacePreviewFile !== file) return;
      if (requestId !== spacePreviewPaletteRequestId) return;
      try {
        const width = img.naturalWidth || img.width;
        const height = img.naturalHeight || img.height;
        if (!width || !height) return;
        const canvas = document.createElement("canvas");
        canvas.width = 48;
        canvas.height = Math.max(1, Math.round((48 * height) / width));
        const ctx = canvas.getContext("2d");
        if (!ctx) return;
        ctx.drawImage(img, 0, 0, canvas.width, canvas.height);
        const data = ctx.getImageData(0, 0, canvas.width, canvas.height).data;
        const counts = new Map<string, number>();
        for (let i = 0; i < data.length; i += 4) {
          if (data[i + 3] < 24) continue;
          const hex = normalizeHexColor(
            `#${[data[i], data[i + 1], data[i + 2]]
              .map((v) => v.toString(16).padStart(2, "0"))
              .join("")}`,
          );
          if (!hex) continue;
          // Quantise to 4 bits per channel so near-identical pixels share a swatch.
          const key = `#${[
            ((data[i] >> 4) & 15) << 4,
            ((data[i + 1] >> 4) & 15) << 4,
            ((data[i + 2] >> 4) & 15) << 4,
          ]
            .map((v) => v.toString(16).padStart(2, "0"))
            .join("")}`;
          counts.set(key, (counts.get(key) ?? 0) + 1);
        }
        const palette = Array.from(counts.entries())
          .sort((a, b) => b[1] - a[1])
          .slice(0, 8)
          .map(([hex]) => hex);
        if (palette.length === 0) return;
        spacePreviewPalette = palette;
        spacePreviewContrastFlipped = false;
        renderSpacePreview();
      } catch {
        // Canvas taint / undecodable image: no palette probe.
      }
    };
    img.onerror = () => {};
    img.src = spacePreviewDataUrl;
  }

  function renderSpacePreview(): void {
    renderSpacePreviewInner();
    bindSpacePreviewProbeActions();
  }

  function renderTextPreviewHtml(l: string): string {
    const title = escapeHtml(t(l, "preview.textTitle"));
    let body = "";
    if (spacePreviewTextLoading && !spacePreviewText) {
      body = `<div class="wheel-space-preview-text-empty">…</div>`;
    } else if (!spacePreviewText || spacePreviewText.text.length === 0) {
      body = `<div class="wheel-space-preview-text-empty">${escapeHtml(t(l, "preview.textEmpty"))}</div>`;
    } else {
      const shown = spacePreviewText.text;
      body = `<pre class="wheel-space-preview-text-body">${escapeHtml(shown)}</pre>${
        spacePreviewText.truncated
          ? `<div class="wheel-space-preview-text-truncated">${escapeHtml(
              t(l, "preview.textTruncated", { chars: shown.length }),
            )}</div>`
          : ""
      }`;
    }
    return `<div class="wheel-space-preview-text" data-text-preview>
      <div class="wheel-space-preview-text-title">${title}</div>
      ${body}
    </div>`;
  }

  function renderSpacePreviewInner(): void {
    if (!spacePreviewOpen || state.files.length === 0) {
      spacePreviewEl.style.display = "none";
      spacePreviewEl.innerHTML = "";
      return;
    }
    const firstFile = state.files[0];
    const fileName = basename(firstFile);
    const extBadge = extLower(firstFile).toUpperCase() || "FILE";
    const dimsText =
      state.imageWidth && state.imageHeight
        ? `${state.imageWidth}×${state.imageHeight}`
        : "";
    const isText = isTextPreviewPath(firstFile);
    const isAudio = isAudioWaveformPath(firstFile);
    const hasWaveform =
      !isText && isAudio && spacePreviewPeaks !== null && spacePreviewPeaks.length > 0;
    const thumbHtml = isText
      ? renderTextPreviewHtml(lang())
      : hasWaveform
        ? `<canvas class="wheel-space-preview-waveform" width="376" height="264" aria-label="${escapeHtml(fileName)}"></canvas>`
        : spacePreviewDataUrl
          ? `<img class="wheel-space-preview-img" src="${escapeHtml(spacePreviewDataUrl)}" alt="${escapeHtml(fileName)}" />`
          : `<div class="wheel-space-preview-fallback">${UI_ICONS.image}</div>`;
    const durationText =
      isAudio && hasWaveform && spacePreviewAudioDuration !== null
        ? formatAudioDuration(spacePreviewAudioDuration)
        : "";
    const paletteHtml = renderPaletteProbeHtml(lang());

    spacePreviewEl.innerHTML = `
      <div class="wheel-space-preview-media${isText ? " is-text" : ""}">${thumbHtml}</div>
      <div class="wheel-space-preview-meta">
        <div class="wheel-space-preview-name" title="${escapeHtml(firstFile)}">${escapeHtml(fileName)}</div>
        <div class="wheel-space-preview-badges">
          <span class="wheel-space-preview-badge">${escapeHtml(extBadge)}</span>
          ${dimsText ? `<span class="wheel-space-preview-dims">${escapeHtml(dimsText)}</span>` : ""}
          ${durationText ? `<span class="wheel-space-preview-dims">${escapeHtml(durationText)}</span>` : ""}
        </div>
      </div>
      ${paletteHtml}
    `;
    spacePreviewEl.style.display = "flex";
    if (hasWaveform) {
      const canvas =
        spacePreviewEl.querySelector<HTMLCanvasElement>(
          ".wheel-space-preview-waveform",
        );
      const ctx = canvas?.getContext("2d");
      if (canvas && ctx && spacePreviewPeaks) {
        const bars = waveformBars(spacePreviewPeaks, canvas.width, canvas.height, 2);
        const styles = getComputedStyle(canvas);
        ctx.fillStyle =
          styles.getPropertyValue("--waveform-bar").trim() ||
          getComputedStyle(spacePreviewEl).getPropertyValue("--apple-link-blue").trim() ||
          "#2997ff";
        for (const bar of bars) {
          ctx.beginPath();
          ctx.roundRect(bar.x, bar.y, bar.width, bar.height, Math.min(2, bar.width / 2));
          ctx.fill();
        }
        const midY = canvas.height / 2;
        ctx.strokeStyle = "rgba(255, 255, 255, 0.18)";
        ctx.lineWidth = 1;
        ctx.beginPath();
        ctx.moveTo(0, midY);
        ctx.lineTo(canvas.width, midY);
        ctx.stroke();
      }
    }
  }

  function closeSpacePreview(): void {
    if (!spacePreviewOpen) return;
    spacePreviewOpen = false;
    spacePreviewFile = "";
    spacePreviewPeaks = null;
    spacePreviewAudioDuration = null;
    spacePreviewText = null;
    spacePreviewTextLoading = false;
    spacePreviewTextRequestId++;
    spacePreviewPalette = [];
    spacePreviewContrastFlipped = false;
    spacePreviewPaletteRequestId++;
    spacePreviewEl.style.display = "none";
    spacePreviewEl.innerHTML = "";
  }

  function openSpacePreview(): void {
    if (phase !== "idle" || state.mode !== "convert" || state.files.length === 0 || cropModalOpen) {
      return;
    }
    clearDwell();
    clearOuterArc();
    const firstFile = state.files[0];
    spacePreviewOpen = true;
    spacePreviewFile = firstFile;
    spacePreviewDataUrl = thumbnailDataUrl;
    spacePreviewPeaks = null;
    spacePreviewAudioDuration = null;
    spacePreviewText = null;
    spacePreviewTextLoading = false;
    const textRequestId = ++spacePreviewTextRequestId;
    if (isTextPreviewPath(firstFile)) {
      spacePreviewTextLoading = true;
    }
    renderSpacePreview();
    if (isTextPreviewPath(firstFile)) {
      void getTextPreview(firstFile)
        .then((res) => {
          if (disposed || !spacePreviewOpen || spacePreviewFile !== firstFile) return;
          if (textRequestId !== spacePreviewTextRequestId) return;
          spacePreviewText =
            res && typeof res.text === "string"
              ? {
                  text: res.text,
                  truncated: Boolean(res.truncated),
                  bytes: Number(res.bytes) || 0,
                }
              : { text: "", truncated: false, bytes: 0 };
          spacePreviewTextLoading = false;
          renderSpacePreview();
        })
        .catch(() => {
          if (disposed || !spacePreviewOpen || spacePreviewFile !== firstFile) return;
          if (textRequestId !== spacePreviewTextRequestId) return;
          spacePreviewText = { text: "", truncated: false, bytes: 0 };
          spacePreviewTextLoading = false;
          renderSpacePreview();
        });
      return;
    }
    if (isAudioWaveformPath(firstFile)) {
      void getAudioPeaks(firstFile, 120)
        .then((res) => {
          if (disposed || !spacePreviewOpen || spacePreviewFile !== firstFile) return;
          if (res.ok && res.peaks.length > 0) {
            spacePreviewPeaks = res.peaks;
            spacePreviewAudioDuration = res.durationSeconds;
            renderSpacePreview();
          }
        })
        .catch(() => {});
    }
    void getThumbnail(firstFile, 512)
      .then((res) => {
        if (disposed || !spacePreviewOpen || spacePreviewFile !== firstFile) return;
        if (res.ok && res.pngBase64) {
          const mime = res.pngBase64.startsWith("PHN2Zy") ? "image/svg+xml" : "image/png";
          spacePreviewDataUrl = `data:${mime};base64,${res.pngBase64}`;
          renderSpacePreview();
          loadSpacePreviewPalette();
        }
      })
      .catch(() => {});
  }

  function getCropImageLayout(): {
    stageW: number;
    stageH: number;
    imgRect: ContainedImageRect;
    img: HTMLImageElement | null;
  } {
    const stage = cropModalEl.querySelector<HTMLElement>(".wheel-crop-stage");
    const img = cropModalEl.querySelector<HTMLImageElement>(".wheel-crop-img");
    const stageRect = stage?.getBoundingClientRect();
    const stageW =
      typeof stage?.clientWidth === "number" && stage.clientWidth > 0
        ? stage.clientWidth
        : stageRect && stageRect.width > 0
          ? stageRect.width
          : 0;
    const stageH =
      typeof stage?.clientHeight === "number" && stage.clientHeight > 0
        ? stage.clientHeight
        : stageRect && stageRect.height > 0
          ? stageRect.height
          : 0;
    const naturalW = img && typeof img.naturalWidth === "number" ? img.naturalWidth : 0;
    const naturalH = img && typeof img.naturalHeight === "number" ? img.naturalHeight : 0;
    return {
      stageW,
      stageH,
      imgRect: computeContainedImageRect(stageW, stageH, naturalW, naturalH),
      img,
    };
  }

  function formatCropDimsText(): string {
    const img = cropModalEl.querySelector<HTMLImageElement>(".wheel-crop-img");
    const naturalW = img && typeof img.naturalWidth === "number" && img.naturalWidth > 0 ? img.naturalWidth : 0;
    const naturalH = img && typeof img.naturalHeight === "number" && img.naturalHeight > 0 ? img.naturalHeight : 0;
    const baseW = state.imageWidth || naturalW || 1000;
    const baseH = state.imageHeight || naturalH || 1000;
    const w = Math.max(1, Math.round(cropRect.width * baseW));
    const h = Math.max(1, Math.round(cropRect.height * baseH));
    return `${w}×${h}`;
  }

  function updateCropBoxDom(): void {
    const boxEl = cropModalEl.querySelector<HTMLElement>(".wheel-crop-box");
    const dimsEl = cropModalEl.querySelector<HTMLElement>("#wheel-crop-dims");
    if (boxEl) {
      const { stageW, stageH, imgRect } = getCropImageLayout();
      if (stageW > 0 && stageH > 0) {
        const leftPct = ((imgRect.left + cropRect.x * imgRect.width) / stageW) * 100;
        const topPct = ((imgRect.top + cropRect.y * imgRect.height) / stageH) * 100;
        const widthPct = ((cropRect.width * imgRect.width) / stageW) * 100;
        const heightPct = ((cropRect.height * imgRect.height) / stageH) * 100;
        boxEl.style.left = `${leftPct.toFixed(2)}%`;
        boxEl.style.top = `${topPct.toFixed(2)}%`;
        boxEl.style.width = `${widthPct.toFixed(2)}%`;
        boxEl.style.height = `${heightPct.toFixed(2)}%`;
      } else {
        boxEl.style.left = `${(cropRect.x * 100).toFixed(2)}%`;
        boxEl.style.top = `${(cropRect.y * 100).toFixed(2)}%`;
        boxEl.style.width = `${(cropRect.width * 100).toFixed(2)}%`;
        boxEl.style.height = `${(cropRect.height * 100).toFixed(2)}%`;
      }
    }
    if (dimsEl) {
      dimsEl.textContent = formatCropDimsText();
    }
  }

  function releaseCropPointerCapture(): void {
    if (cropCaptureTarget && cropCapturePointerId !== null) {
      const capTarget = cropCaptureTarget as unknown as {
        releasePointerCapture?: (id: number) => void;
        hasPointerCapture?: (id: number) => boolean;
      };
      if (typeof capTarget.releasePointerCapture === "function") {
        try {
          if (
            typeof capTarget.hasPointerCapture !== "function" ||
            capTarget.hasPointerCapture(cropCapturePointerId)
          ) {
            capTarget.releasePointerCapture(cropCapturePointerId);
          }
        } catch {
          // Ignore already-released synthetic pointers
        }
      }
    }
    cropCaptureTarget = null;
    cropCapturePointerId = null;
  }

  const onCropPointerMove = (ev: PointerEvent) => {
    if (!cropModalOpen || !cropDraggingMode || !cropDragStart) return;
    const { imgRect } = getCropImageLayout();
    const w = imgRect.width > 0 ? imgRect.width : 240;
    const h = imgRect.height > 0 ? imgRect.height : 180;
    const dx = (ev.clientX - cropDragStart.clientX) / w;
    const dy = (ev.clientY - cropDragStart.clientY) / h;
    const s = cropDragStart.rect;
    const minSize = 0.08;

    if (cropDraggingMode === "move") {
      cropRect = {
        x: Math.max(0, Math.min(1 - s.width, s.x + dx)),
        y: Math.max(0, Math.min(1 - s.height, s.y + dy)),
        width: s.width,
        height: s.height,
      };
    } else {
      let left = s.x;
      let top = s.y;
      let right = s.x + s.width;
      let bottom = s.y + s.height;
      if (cropDraggingMode === "nw" || cropDraggingMode === "sw") {
        left = Math.max(0, Math.min(right - minSize, s.x + dx));
      }
      if (cropDraggingMode === "ne" || cropDraggingMode === "se") {
        right = Math.min(1, Math.max(left + minSize, s.x + s.width + dx));
      }
      if (cropDraggingMode === "nw" || cropDraggingMode === "ne") {
        top = Math.max(0, Math.min(bottom - minSize, s.y + dy));
      }
      if (cropDraggingMode === "sw" || cropDraggingMode === "se") {
        bottom = Math.min(1, Math.max(top + minSize, s.y + s.height + dy));
      }
      cropRect = { x: left, y: top, width: right - left, height: bottom - top };
    }
    updateCropBoxDom();
  };

  const onCropPointerUp = () => {
    cropDraggingMode = null;
    cropDragStart = null;
    releaseCropPointerCapture();
    window.removeEventListener("pointermove", onCropPointerMove);
    window.removeEventListener("pointerup", onCropPointerUp);
    window.removeEventListener("pointercancel", onCropPointerUp);
  };

  function closeCropModal(): void {
    cropDraggingMode = null;
    cropDragStart = null;
    releaseCropPointerCapture();
    window.removeEventListener("pointermove", onCropPointerMove);
    window.removeEventListener("pointerup", onCropPointerUp);
    window.removeEventListener("pointercancel", onCropPointerUp);
    if (!cropModalOpen) return;
    cropModalOpen = false;
    cropModalEl.style.display = "none";
    cropModalEl.innerHTML = "";
  }

  async function applyManualCrop(): Promise<void> {
    if (!cropModalOpen || getPhase() !== "idle" || state.files.length === 0) return;
    const filesSnapshot = [...state.files];
    const rectSnapshot = { ...cropRect };
    closeCropModal();
    const l = lang();
    conversionInFlight = true;
    void playWheelFeedback("generic");
    startConversionVisual(t(l, "wheel.tool.crop_manual_short"));
    stepLabel = t(l, "wheel.tool.crop_manual");

    try {
      const res = await executeManualCrop(filesSnapshot, rectSnapshot);
      if (disposed) return;
      if (conversionInFlight && getPhase() === "converting") {
        handleConversionComplete(res);
      }
    } catch (err) {
      if (disposed) return;
      if (conversionInFlight && getPhase() === "converting") {
        handleConversionComplete({
          success: false,
          results: [],
          error: formatError(err),
        });
      }
    }
  }

  function renderCropModal(): void {
    if (!cropModalOpen) {
      cropModalEl.style.display = "none";
      cropModalEl.innerHTML = "";
      return;
    }
    const l = lang();
    const previewHtml = cropPreviewDataUrl
      ? `<img class="wheel-crop-img" src="${escapeHtml(cropPreviewDataUrl)}" alt="" draggable="false" />`
      : `<div class="wheel-crop-fallback">${UI_ICONS.image}</div>`;

    cropModalEl.setAttribute("aria-label", t(l, "wheel.cropModalTitle"));
    cropModalEl.innerHTML = `
      <div class="wheel-crop-header">
        <span class="wheel-crop-title">${escapeHtml(t(l, "wheel.cropModalTitle"))}</span>
        <span class="wheel-crop-dims" id="wheel-crop-dims">${escapeHtml(formatCropDimsText())}</span>
      </div>
      <div class="wheel-crop-stage">
        ${previewHtml}
        <div class="wheel-crop-box" style="left:${(cropRect.x * 100).toFixed(2)}%;top:${(cropRect.y * 100).toFixed(2)}%;width:${(cropRect.width * 100).toFixed(2)}%;height:${(cropRect.height * 100).toFixed(2)}%">
          <span class="wheel-crop-handle is-nw" data-crop-handle="nw"></span>
          <span class="wheel-crop-handle is-ne" data-crop-handle="ne"></span>
          <span class="wheel-crop-handle is-sw" data-crop-handle="sw"></span>
          <span class="wheel-crop-handle is-se" data-crop-handle="se"></span>
        </div>
      </div>
      <div class="wheel-crop-footer">
        <button type="button" class="wheel-crop-btn" id="wheel-crop-cancel">${escapeHtml(t(l, "common.cancel"))}</button>
        <button type="button" class="wheel-crop-btn is-primary" id="wheel-crop-apply">${escapeHtml(t(l, "wheel.cropApply"))}</button>
      </div>
    `;
    cropModalEl.style.display = "flex";

    const imgEl = cropModalEl.querySelector<HTMLImageElement>(".wheel-crop-img");
    if (imgEl) {
      imgEl.addEventListener("load", () => {
        if (!disposed && cropModalOpen) {
          updateCropBoxDom();
        }
      });
    }
    updateCropBoxDom();

    cropModalEl.querySelector("#wheel-crop-cancel")?.addEventListener("click", (ev) => {
      ev.stopPropagation();
      closeCropModal();
    });
    cropModalEl.querySelector("#wheel-crop-apply")?.addEventListener("click", (ev) => {
      ev.stopPropagation();
      void applyManualCrop();
    });

    const boxEl = cropModalEl.querySelector<HTMLElement>(".wheel-crop-box");
    boxEl?.addEventListener("pointerdown", (ev) => {
      ev.preventDefault();
      ev.stopPropagation();
      const target = ev.target instanceof Element ? ev.target : null;
      const handleEl = target?.closest<HTMLElement>("[data-crop-handle]");
      const mode = (handleEl?.dataset.cropHandle as "nw" | "ne" | "sw" | "se" | undefined) ?? "move";
      cropDraggingMode = mode;
      cropDragStart = {
        clientX: ev.clientX,
        clientY: ev.clientY,
        rect: { ...cropRect },
      };
      if (typeof ev.pointerId === "number") {
        const capTarget = boxEl as unknown as {
          setPointerCapture?: (id: number) => void;
        };
        if (typeof capTarget.setPointerCapture === "function") {
          try {
            capTarget.setPointerCapture(ev.pointerId);
            cropCaptureTarget = boxEl;
            cropCapturePointerId = ev.pointerId;
          } catch {
            cropCaptureTarget = null;
            cropCapturePointerId = null;
          }
        }
      }
      window.addEventListener("pointermove", onCropPointerMove);
      window.addEventListener("pointerup", onCropPointerUp);
      window.addEventListener("pointercancel", onCropPointerUp);
    });
    boxEl?.addEventListener("lostpointercapture", onCropPointerUp);
  }

  function openCropModal(): void {
    if (phase !== "idle" || state.files.length === 0) return;
    closeSpacePreview();
    clearDwell();
    clearOuterArc();
    setActiveIndex(-1, { skipStep: true });
    cropModalOpen = true;
    cropRect = { x: 0.1, y: 0.1, width: 0.8, height: 0.8 };
    cropPreviewDataUrl = thumbnailDataUrl;
    renderCropModal();
    const firstFile = state.files[0];
    void getThumbnail(firstFile, 512)
      .then((res) => {
        if (disposed || !cropModalOpen || state.files[0] !== firstFile) return;
        if (res.ok && res.pngBase64) {
          const mime = res.pngBase64.startsWith("PHN2Zy") ? "image/svg+xml" : "image/png";
          cropPreviewDataUrl = `data:${mime};base64,${res.pngBase64}`;
          const img = cropModalEl.querySelector<HTMLImageElement>(".wheel-crop-img");
          if (img) {
            img.src = cropPreviewDataUrl;
          } else {
            renderCropModal();
          }
        }
      })
      .catch(() => {});
  }

  function activateOuterToken(token: string, forceRaw = false): void {
    if (token === "CROP_MANUAL") {
      openCropModal();
      return;
    }
    void commitFormatConversion(token, forceRaw);
  }

  async function commitFormatConversion(
    formatId: string,
    forceRaw = false,
    groupTargets?: readonly string[],
  ): Promise<void> {
    if (getPhase() !== "idle" || state.files.length === 0) return;
    // Group-by-type: a picked kind converts only its own files (targets are that kind's).
    const pickedGroup = groupTargets ? currentTypeGroup() : null;
    const filesSnapshot = pickedGroup ? filesOfGroup(pickedGroup) : [...state.files];
    if (filesSnapshot.length === 0) return;
    const meta = getFormatMeta(formatId, lang());
    conversionInFlight = true;
    void playWheelFeedback("generic");
    startConversionVisual(meta.shortLabel);
    // Tool labels are terse ("9:16"); the progress line names the action instead of "→ 9:16".
    if (isImageToolToken(formatId)) stepLabel = meta.title;

    try {
      const isMerge = formatId === "MERGE_PDF";
      const mergeFlags =
        isMerge && mergePdfAvailable() ? mergePageSizeFlags(mergePageSizeOption) : undefined;
      const res = await executeConversion(filesSnapshot, [formatId], {
        rawMode: Boolean(rawMode || forceRaw),
        ...(mergeFlags
          ? { mergePageSize: mergeFlags.pageSize, mergeOrientation: mergeFlags.orientation }
          : {}),
      });
      if (disposed) return;
      if (conversionInFlight && getPhase() === "converting") {
        handleConversionComplete(res);
      }
    } catch (err) {
      if (disposed) return;
      if (conversionInFlight && getPhase() === "converting") {
        handleConversionComplete({
          success: false,
          results: [],
          error: formatError(err),
        });
      }
    }
  }

  /**
   * Shared error presentation for tool actions (Mesh Studio, Hero Studio): hub
   * message, shell shake and the screen-reader announcement, in one place.
   */
  function reportToolError(err: unknown): void {
    if (disposed) return;
    phase = "error";
    lastErrorMsg = formatError(err);
    void playWheelFeedback("error");
    shellEl.classList.remove("is-error-shake");
    void shellEl.offsetWidth;
    shellEl.classList.add("is-error-shake");
    renderHub();
    announce(
      formatCompletionAnnouncement({
        ok: false,
        errorMessage: lastErrorMsg,
        lang: lang(),
      }),
      { force: true },
    );
  }

  /**
   * Tools face: hands the selected images to Mesh Studio. Nothing is converted;
   * on success the wheel closes, on failure it shows its usual error hub.
   */
  async function commitOpenMeshStudio(): Promise<void> {
    if (phase !== "idle" || state.files.length === 0) return;
    const filesSnapshot = [...state.files];
    try {
      await openMeshStudio(filesSnapshot);
      if (disposed) return;
      void playWheelFeedback("success");
      requestDismiss("open-mesh-studio");
    } catch (err) {
      reportToolError(err);
    }
  }

  /**
   * Tools face: opens the Hero Studio panel for the selected 3D files (FBX/GLB/GLTF/OBJ;
   * OBJ is a static mesh). The panel module owns its own DOM on document.body and reports
   * back with the `hero-studio-closed` window event; the wheel stays open and inert until then.
   */
  function openHeroStudioForSelection(): void {
    if (phase !== "idle" || state.files.length === 0 || heroStudioOpen || closing) return;
    const filesSnapshot = [...state.files];
    heroStudioOpen = true;
    clearAutoClose();
    try {
      openHeroStudio(filesSnapshot);
      void playWheelFeedback("generic");
    } catch (err) {
      heroStudioOpen = false;
      reportToolError(err);
    }
  }

  async function commitCreateNew(kind: WheelActionItem): Promise<void> {
    if (phase !== "idle" || !kind.enabled) return;
    closeSpacePreview();
    closeCropModal();
    clearDwell();
    clearOuterArc();
    clearAutoClose();
    stopProgressLoop();
    stopPhysicsLoop();
    lastCanvasPointerPos = null;
    currentPointerCanvas = null;
    springField.snapToRest();
    hubTetherEl.style.opacity = "0";
    conversionInFlight = false;
    void playWheelFeedback("generic");
    activeActionLabel = kind.label;
    activeTargetFormat = kind.label;
    successLocationLabel = "";
    lastCreatedPath = "";
    lastAnnouncedMilestone = 0;
    phase = "converting";
    stepLabel = kind.subtitle;
    displayedPercent = 40;
    targetPercent = 85;
    progressLayer.style.display = "block";
    progressArcEl.classList.remove("is-success", "is-error");
    progressTipEl.style.display = "block";
    progressRayEl.style.display = "block";
    renderSectors();
    updateProgressVisuals();
    renderHub();
    announce(t(lang(), "wheel.creatingKind", { label: kind.label }), { force: true });

    try {
      const res = await executeCreateNew(kind.id, state.targetFolder);
      if (disposed) return;
      phase = "success";
      const createdName = basename(res.path);
      const parentDir = dirname(res.path);
      activeActionLabel = createdName;
      lastCreatedPath = res.path;
      successLocationLabel =
        parentDir && parentDir !== "/"
          ? basename(parentDir)
          : res.path.startsWith("/")
            ? "/"
            : "";
      progressArcEl.classList.remove("is-error");
      progressArcEl.classList.add("is-success");
      progressArcEl.setAttribute("d", progressArcSvgPath(99.9, WHEEL_PROGRESS_RADIUS));
      progressTipEl.style.display = "none";
      progressRayEl.style.display = "none";
      void playWheelFeedback("success");
      renderHub();
      announce(
        formatCompletionAnnouncement({ ok: true, createdLabel: createdName, lang: lang() }),
        { force: true },
      );
      clearAutoClose();
      const closeDelayMs = res.renameTriggered ? 120 : 420;
      autoCloseTimer = window.setTimeout(() => {
        if (!disposed) requestDismiss("create-new-completed");
      }, closeDelayMs);
    } catch (err) {
      if (disposed) return;
      phase = "error";
      lastErrorMsg = formatError(err);
      progressArcEl.classList.remove("is-success");
      progressArcEl.classList.add("is-error");
      progressArcEl.setAttribute("d", progressArcSvgPath(99.9, WHEEL_PROGRESS_RADIUS));
      progressTipEl.style.display = "none";
      progressRayEl.style.display = "none";
      void playWheelFeedback("error");
      shellEl.classList.remove("is-error-shake");
      void shellEl.offsetWidth;
      shellEl.classList.add("is-error-shake");
      renderHub();
      announce(
        formatCompletionAnnouncement({ ok: false, errorMessage: lastErrorMsg, lang: lang() }),
        { force: true },
      );
    }
  }

  /** Turns the page, or steps into / out of a tool group or a file-type group, and re-renders. */
  function followNavigation(navigation: SlotNavigation): void {
    activeIndex = -1;
    clearDwell();
    clearOuterArc();
    if (navigation.kind === "page") {
      page = navigation.page;
    } else if (navigation.kind === "typeGroup") {
      activeTypeGroup = navigation.group;
      page = 0;
    } else {
      toolGroup = navigation.group;
      page = 0;
    }
    void playWheelFeedback("level");
    updateModePillUI();
    renderSectors();
    renderHub();
    if (navigation.kind === "page") {
      announce(formatPageFlipAnnouncement(page, totalPages, lang()), { force: true });
    } else if (navigation.kind === "typeGroup") {
      announce(
        navigation.group !== null
          ? groupLabel(navigation.group)
          : t(lang(), "wheel.groupByType"),
        { force: true },
      );
    } else {
      announce(
        navigation.group
          ? getToolGroupMeta(navigation.group, lang()).title
          : t(lang(), "wheel.faceTools"),
        { force: true },
      );
    }
  }

  function activateSlot(idx: number, options: { forceRaw?: boolean } = {}): void {
    if (phase !== "idle") return;
    const slot = slots[idx];
    if (!slot) return;

    const navigation = slotNavigation(slot);
    if (navigation) {
      const wasFocusInsideSectors =
        document.activeElement instanceof Element &&
        sectorsLayer.contains(document.activeElement);
      followNavigation(navigation);
      if (wasFocusInsideSectors) {
        const firstFocusIdx = slots.findIndex((s) => isSlotActionable(s));
        if (firstFocusIdx >= 0) {
          sectorGroups[firstFocusIdx]?.focus();
        }
      }
      return;
    }

    if (slot.kind !== "item" || !slot.item.enabled) return;

    clearPulseTimer();
    const pulsedId = slot.item.id;
    pulsingSlotId = pulsedId;
    pulseTimer = window.setTimeout(() => {
      pulseTimer = null;
      if (pulsingSlotId === pulsedId) {
        pulsingSlotId = null;
        for (const g of sectorGroups) g.classList.remove("is-pulsing");
        for (const p of glassPucks) p.classList.remove("is-pulsing");
      }
    }, 260);

    const group = sectorGroups[idx];
    const body = sectorBodies[idx];
    const puck = glassPucks[idx];
    if (body) body.style.transform = "";
    if (puck) puck.style.transform = "";
    group?.classList.add("is-pulsing");
    puck?.classList.add("is-pulsing");

    if (state.mode === "new") {
      void commitCreateNew(slot.item);
    } else if (slot.item.id === OPEN_MESH_STUDIO_TOKEN) {
      void commitOpenMeshStudio();
    } else if (slot.item.id === HERO_RETARGET_TOKEN) {
      openHeroStudioForSelection();
    } else {
      void commitFormatConversion(slot.item.id, Boolean(options.forceRaw), slot.item.groupTargets);
    }
  }

  function resetTransientState(): void {
    conversionInFlight = false;
    isDragHovering = false;
    isHoveringControl = false;
    isHoveringHub = false;
    closeSpacePreview();
    closeCropModal();
    lastDomPointerMoveAt = 0;
    lastMonitorPointerMoveAt = 0;
    lastReleaseHandledAt = 0;
    lastMonitorPointerPos = null;
    lastCanvasPointerPos = null;
    currentPointerCanvas = null;
    lastDragCoords = null;
    latchedDwellSlot = -1;
    clearDwell();
    clearOuterArc();
    clearAutoClose();
    clearDismissTimer();
    clearDiagResetTimer();
    clearPulseTimer();
    stopProgressLoop();
    stopPhysicsLoop();
    springField.setPointer(null, null, -1);
    springField.snapToRest();
    hubTetherEl.style.opacity = "0";
  }

  function resetClosedLocally(): void {
    closing = false;
    phase = "idle";
    activeIndex = -1;
    resetTransientState();
    shellEl.classList.remove("is-closing", "is-error-shake", "is-reopening");
    progressLayer.style.display = "none";
    for (const group of sectorGroups) {
      group.classList.remove("is-pulsing");
    }
    for (const puck of glassPucks) {
      puck.classList.remove("is-pulsing");
    }
    updateSectorHighlightClasses();
    applySpringFrame(springField.step(0.016));
  }

  function requestDismiss(reason: string): void {
    if (closing) return;
    closing = true;
    resetTransientState();
    shellEl.classList.add("is-closing");
    const dismissDelayMs = prefersReducedMotion() ? 0 : 120;
    dismissTimer = window.setTimeout(() => {
      dismissTimer = null;
      if (!disposed) {
        void dismissWheel(reason);
      }
    }, dismissDelayMs);
  }

  function clientToCanvasPoint(clientX: number, clientY: number): { x: number; y: number } {
    const rect = svgEl.getBoundingClientRect();
    const scaleX = rect.width > 0 ? WHEEL_CANVAS_SIZE / rect.width : 1;
    const scaleY = rect.height > 0 ? WHEEL_CANVAS_SIZE / rect.height : 1;
    return {
      x: (clientX - rect.left) * scaleX,
      y: (clientY - rect.top) * scaleY,
    };
  }

  function windowLogicalToCanvasPoint(localX: number, localY: number): { x: number; y: number } {
    if (isTauriRuntime()) {
      return { x: localX, y: localY };
    }
    const rect = svgEl.getBoundingClientRect();
    const scaleX = rect.width > 0 ? WHEEL_CANVAS_SIZE / rect.width : 1;
    const scaleY = rect.height > 0 ? WHEEL_CANVAS_SIZE / rect.height : 1;
    return {
      x: (localX - rect.left) * scaleX,
      y: (localY - rect.top) * scaleY,
    };
  }

  function sameFileList(a: readonly string[], b: readonly string[]): boolean {
    if (a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
      if (a[i] !== b[i]) return false;
    }
    return true;
  }

  async function applyState(next: WheelStatePayload): Promise<void> {
    const epoch = ++stateEpoch;
    const wasClosing = closing;
    closing = false;
    openedAtMs = performance.now();
    conversionInFlight = false;
    isHoveringControl = false;
    isHoveringHub = false;
    closeSpacePreview();
    closeCropModal();
    lastDomPointerMoveAt = 0;
    lastReleaseHandledAt = 0;
    clearDismissTimer();
    shellEl.classList.remove("is-closing", "is-error-shake");
    if (wasClosing) {
      shellEl.classList.add("is-reopening");
      void shellEl.offsetWidth;
      shellEl.classList.remove("is-reopening");
    }
    phase = "idle";
    activeActionLabel = "";
    activeTargetFormat = "";
    successLocationLabel = "";
    lastCreatedPath = "";
    lastAnnouncedMilestone = -1;
    lastErrorMsg = "";
    diagBtnState = "idle";
    diagBtnFailReason = "";
    lastResults = [];
    clearDwell();
    clearOuterArc();
    clearAutoClose();
    clearDiagResetTimer();
    clearPulseTimer();
    stopProgressLoop();
    progressLayer.style.display = "none";

    const filesChanged = next.files.join("\n") !== state.files.join("\n");
    const modeOrFilesChanged = next.mode !== state.mode || filesChanged;

    state = next;
    shellEl.classList.toggle("is-drag-mode", Boolean(state.isDrag));
    lastMonitorPointerPos = { x: next.originX, y: next.originY };
    lastMonitorPointerMoveAt = next.isDrag ? performance.now() : 0;
    if (wasClosing || filesChanged) {
      rawMode = false;
      face = "formats";
      resetGroupFace();
    }
    if (wasClosing || filesChanged) {
      mergePageSizeOption = "ORIGINAL";
    } else if (!mergePdfAvailable()) {
      mergePageSizeOption = "ORIGINAL";
    }
    if (modeOrFilesChanged) {
      page = 0;
      activeIndex = -1;
      latchedDwellSlot = -1;
      toolGroup = null;
    }
    if (!toolFaceAvailable()) {
      face = "formats";
      toolGroup = null;
    }
    if (!groupByTypeAvailable()) {
      resetGroupFace();
    }

    // Render immediately so stale sectors from an earlier mode/selection are cleared before async IPC fetches.
    lastCanvasPointerPos = null;
    currentPointerCanvas = null;
    for (const group of sectorGroups) {
      group.classList.remove("is-pulsing");
    }
    for (const puck of glassPucks) {
      puck.classList.remove("is-pulsing");
    }
    updateModePillUI();
    renderSectors();
    updateCursorProximity(next.originX, next.originY);
    renderHub();
    void refreshThumbnail();

    if (next.mode === "new") {
      const [latestPrefs, latestKinds] = await Promise.all([
        getPreferences().catch(() => null),
        getNewFileKinds().catch(() => null),
      ]);
      if (disposed || epoch !== stateEpoch) return;
      if (latestPrefs) prefs = latestPrefs;
      if (latestKinds) {
        builtInKinds = latestKinds.kinds;
        userTemplates = latestKinds.templates;
      }
      updateModePillUI();
      renderSectors();
      renderHub();
    } else {
      const latestPrefs = await getPreferences().catch(() => null);
      if (disposed || epoch !== stateEpoch) return;
      if (latestPrefs) {
        prefs = latestPrefs;
      }
      updateModePillUI();
      renderSectors();
      renderHub();
    }

    announce(
      formatWheelOpenAnnouncement({
        mode: state.mode,
        fileCount: state.files.length,
        optionCount: currentItemsCount,
        page,
        totalPages,
        lang: lang(),
      }),
      { force: true },
    );
  }

  async function handleIncomingFiles(paths: string[]): Promise<boolean> {
    if (paths.length === 0) return false;
    if (
      state.mode === "convert" &&
      sameFileList(paths, state.files) &&
      (state.compatibleFormats.length > 0 ||
        state.batchActions.length > 0 ||
        Boolean(state.availabilityMessage))
    ) {
      return false;
    }
    const epochBefore = stateEpoch;
    const inspected = await inspectFiles(paths).catch(() => null);
    if (!inspected || disposed || closing || phase !== "idle" || stateEpoch !== epochBefore) return false;
    await applyState({
      ...state,
      mode: "convert",
      files: inspected.files,
      compatibleFormats: inspected.compatibleFormats,
      batchActions: inspected.batchActions,
      toolActions: inspected.toolActions ?? [],
      groups: inspected.groups ?? [],
      availabilityMessage: inspected.availabilityMessage,
      lastSuccessfulTarget: inspected.lastSuccessfulTarget ?? null,
      engineAdvice: inspected.engineAdvice ?? [],
      family: inspected.family ?? null,
      imageWidth: inspected.imageWidth ?? null,
      imageHeight: inspected.imageHeight ?? null,
    });
    return true;
  }

  /** Turns the wheel to the hovering drag's files, unless it shows them already. */
  async function adoptHoveredDrag(): Promise<void> {
    if (disposed || closing || phase !== "idle" || conversionInFlight) return;
    if (adoptingHoveredDrag || hoveredDragPaths.length === 0 || hoveredDragAttempts >= 3) return;
    if (state.mode === "convert" && sameFileList(hoveredDragPaths, state.files)) return;
    adoptingHoveredDrag = true;
    hoveredDragAttempts += 1;
    try {
      await handleIncomingFiles(hoveredDragPaths);
    } finally {
      adoptingHoveredDrag = false;
    }
  }

  async function toggleMode(requested?: WheelMode): Promise<void> {
    if (phase !== "idle") return;
    const target: WheelMode =
      requested ?? (state.mode === "convert" ? "new" : "convert");
    if (target === state.mode || state.isDrag || isDragHovering) return;
    if (target === "convert" && state.files.length === 0) {
      // Gracefully remain in New File mode if no files are selected
      void playWheelFeedback("error");
      return;
    }
    const epochBefore = stateEpoch;
    try {
      const updated = await switchWheelMode(target);
      if (!disposed && !closing && !isDragHovering && stateEpoch === epochBefore) {
        await applyState({ ...state, mode: updated.mode, targetFolder: updated.targetFolder });
      }
    } catch {
      void playWheelFeedback("error");
    }
  }

  function toggleRawMode(): void {
    if (phase !== "idle" || state.mode !== "convert") return;
    rawMode = !rawMode;
    void playWheelFeedback("tick");
    updateModePillUI();
    renderHub();
    announce(rawMode ? t(lang(), "wheel.mode.raw") : t(lang(), "wheel.mode.smart"), {
      force: true,
    });
  }

  function cycleMergePageSize(): void {
    if (phase !== "idle" || !mergePdfAvailable()) return;
    mergePageSizeOption = normalizeMergePageSizeOption(
      nextMergePageSizeOption(mergePageSizeOption),
    );
    void playWheelFeedback("tick");
    updateModePillUI();
    renderHub();
    announce(t(lang(), mergeSizeLabelKey(mergePageSizeOption)), { force: true });
  }

  function toggleFace(): void {
    if (phase !== "idle" || !toolFaceAvailable()) return;
    closeSpacePreview();
    closeCropModal();
    resetGroupFace();
    face = face === "tools" ? "formats" : "tools";
    toolGroup = null;
    page = 0;
    activeIndex = -1;
    latchedDwellSlot = -1;
    clearDwell();
    clearOuterArc();
    void playWheelFeedback("level");
    updateModePillUI();
    renderSectors();
    renderHub();
    announce(face === "tools" ? t(lang(), "wheel.faceTools") : t(lang(), "wheel.faceFormats"), {
      force: true,
    });
  }

  function toggleGroupByType(): void {
    if (phase !== "idle" || !groupByTypeAvailable()) return;
    closeSpacePreview();
    closeCropModal();
    if (face === "tools") {
      face = "formats";
      toolGroup = null;
    }
    groupByTypeOn = !groupByTypeOn;
    activeTypeGroup = null;
    page = 0;
    activeIndex = -1;
    latchedDwellSlot = -1;
    clearDwell();
    clearOuterArc();
    void playWheelFeedback("level");
    updateModePillUI();
    renderSectors();
    renderHub();
    announce(
      groupByTypeOn
        ? t(lang(), "wheel.groupByType")
        : t(lang(), "wheel.groupAllFiles"),
      { force: true },
    );
  }

  rawToggleBtn.addEventListener("click", (ev) => {
    ev.stopPropagation();
    rawToggleBtn.blur();
    toggleRawMode();
  });

  faceToggleBtn.addEventListener("click", (ev) => {
    ev.stopPropagation();
    faceToggleBtn.blur();
    toggleFace();
  });

  mergeSizeToggleBtn.addEventListener("click", (ev) => {
    ev.stopPropagation();
    mergeSizeToggleBtn.blur();
    cycleMergePageSize();
  });
  groupToggleBtn.addEventListener("click", (ev) => {
    ev.stopPropagation();
    groupToggleBtn.blur();
    toggleGroupByType();
  });

  // Mode pill listeners
  for (const btn of modeButtons) {
    btn.addEventListener("click", (ev) => {
      ev.stopPropagation();
      btn.blur();
      const m = btn.dataset.mode as WheelMode;
      void toggleMode(m);
    });
  }

  function handleCanvasPointerMove(pt: { x: number; y: number }, isDragging: boolean): void {
    const distFromCenter = Math.hypot(pt.x - WHEEL_CENTER, pt.y - WHEEL_CENTER);
    isHoveringHub = distFromCenter <= 72;
    if (spacePreviewOpen && distFromCenter > 96) {
      closeSpacePreview();
    }
    if (isToolsFaceActive() && toolGroup === null && openOuterGroupId !== null) {
      const outerHit = hitOuterSubItem(pt.x, pt.y);
      if (outerHit) {
        clearDwell();
        currentPointerCanvas = pt;
        lastCanvasPointerPos = pt;
        setActiveOuterToken(outerHit.token);
        updateCursorProximity(pt.x, pt.y);
        return;
      }
      if (isInOpenOuterCorridor(pt.x, pt.y)) {
        clearDwell();
        currentPointerCanvas = pt;
        lastCanvasPointerPos = pt;
        setActiveOuterToken(null);
        updateCursorProximity(pt.x, pt.y);
        return;
      }
    }

    const hit = getSectorAtPoint(pt.x, pt.y, slots.length, {
      previousIndex: activeIndex,
      innerDeadZoneRadius: 72,
      outerMaxRadius: isDragging ? WHEEL_OUTER_MAX_RADIUS : WHEEL_OUTER_RADIUS + 6,
    });
    currentPointerCanvas = pt;
    lastCanvasPointerPos = pt;
    setActiveOuterToken(null);
    setActiveIndex(hit, { skipStep: true });
    updateCursorProximity(pt.x, pt.y);
  }

  // Single authoritative pointer stream: stageEl captures all wheel hover + controls,
  // with WeakSet dedup so dispatching directly on svgEl or stageEl behaves identically.
  const onPointerMove = (ev: PointerEvent) => {
    if (handledPointerEvents.has(ev)) return;
    handledPointerEvents.add(ev);
    lastDomPointerMoveAt = performance.now();
    if (phase !== "idle" || cropModalOpen) return;
    const target = ev.target;
    if (
      target instanceof Element &&
      target.closest(
        ".wheel-top-bar, .wheel-group-bar, .wheel-page-dots, .wheel-preview-dock, .wheel-hub-pill-btn, .wheel-hub-face-pill",
      )
    ) {
      isHoveringControl = true;
      isHoveringHub = false;
      closeSpacePreview();
      setActiveOuterToken(null);
      setActiveIndex(-1, { skipStep: true });
      updateCursorProximity(null, null);
      return;
    }
    isHoveringControl = false;
    if (slots.length === 0) return;

    if (target instanceof Element && target.closest("#wheel-space-preview")) {
      isHoveringHub = true;
      return;
    }

    const outerBtn =
      target instanceof Element
        ? target.closest<HTMLElement>(".wheel-outer-sub-item[data-sub-token]")
        : null;
    if (outerBtn && isToolsFaceActive() && toolGroup === null && openOuterGroupId !== null) {
      isHoveringHub = false;
      closeSpacePreview();
      clearDwell();
      const token = outerBtn.dataset.subToken ?? null;
      const pt =
        ev.clientX !== 0 || ev.clientY !== 0
          ? clientToCanvasPoint(ev.clientX, ev.clientY)
          : lastCanvasPointerPos;
      if (pt) {
        currentPointerCanvas = pt;
        lastCanvasPointerPos = pt;
      }
      setActiveOuterToken(token);
      if (pt) updateCursorProximity(pt.x, pt.y);
      return;
    }

    if (target instanceof Element && target.closest("#wheel-hub")) {
      isHoveringHub = true;
      const pt =
        ev.clientX === 0 && ev.clientY === 0
          ? { x: WHEEL_CENTER, y: WHEEL_CENTER }
          : clientToCanvasPoint(ev.clientX, ev.clientY);
      currentPointerCanvas = pt;
      lastCanvasPointerPos = pt;
      setActiveOuterToken(null);
      setActiveIndex(-1, { skipStep: true });
      updateCursorProximity(pt.x, pt.y);
      return;
    }
    const pt = clientToCanvasPoint(ev.clientX, ev.clientY);
    const isDragging = state.isDrag || isDragHovering;
    handleCanvasPointerMove(pt, isDragging);
  };

  const onStagePointerLeave = () => {
    isHoveringControl = false;
    isHoveringHub = false;
    if (phase === "idle") {
      closeSpacePreview();
      setActiveOuterToken(null);
      setActiveIndex(-1, { skipStep: true });
      updateCursorProximity(null, null);
    }
  };

  const onSvgPointerLeave = (ev: PointerEvent) => {
    if (phase !== "idle") return;
    const rel = ev.relatedTarget;
    if (rel instanceof Element && (outerArcLayerEl.contains(rel) || rel.closest("#wheel-hub"))) {
      return;
    }
    setActiveOuterToken(null);
    setActiveIndex(-1, { skipStep: true });
    updateCursorProximity(null, null);
  };

  const onSvgPointerDown = () => {
    lastSvgPointerDownAt = performance.now();
  };

  const onSectorFocusIn = (ev: FocusEvent) => {
    if (phase !== "idle" || slots.length === 0) return;
    if (performance.now() - lastSvgPointerDownAt < 250) return;
    const targetEl = ev.target instanceof Element ? ev.target : null;
    const group = targetEl?.closest<SVGGElement>(".wheel-sector-group[data-slot-index]");
    if (!group) return;
    const idx = Number(group.dataset.slotIndex ?? "-1");
    if (Number.isInteger(idx) && idx >= 0 && idx < slots.length && idx !== activeIndex) {
      setActiveIndex(idx);
    }
  };

  const onOuterArcFocusIn = (ev: FocusEvent) => {
    if (phase !== "idle" || !isToolsFaceActive() || toolGroup !== null || !openOuterGroupId) return;
    const targetEl = ev.target instanceof Element ? ev.target : null;
    const btn = targetEl?.closest<HTMLElement>(".wheel-outer-sub-item[data-sub-token]");
    if (!btn) return;
    setActiveOuterToken(btn.dataset.subToken ?? null);
  };

  const onOuterArcClick = (ev: MouseEvent) => {
    if (phase !== "idle") return;
    const targetEl = ev.target instanceof Element ? ev.target : null;
    const btn = targetEl?.closest<HTMLElement>(".wheel-outer-sub-item[data-sub-token]");
    const token = btn?.dataset.subToken;
    if (!token) return;
    ev.stopPropagation();
    (btn as HTMLElement).blur?.();
    activateOuterToken(token, ev.altKey);
  };

  const onSvgClick = (ev: MouseEvent) => {
    if (phase !== "idle" || slots.length === 0) return;
    const targetEl = ev.target instanceof Element ? ev.target : null;
    const sectorGroupEl = targetEl?.closest<SVGGElement>(".wheel-sector-group[data-slot-index]");
    const isSyntheticOrZeroCoord = ev.detail === 0 || (ev.clientX === 0 && ev.clientY === 0);
    let hit = -1;
    if (isSyntheticOrZeroCoord && sectorGroupEl) {
      const idxAttr = Number(sectorGroupEl.dataset.slotIndex ?? "-1");
      if (Number.isInteger(idxAttr)) hit = idxAttr;
    } else {
      const pt = clientToCanvasPoint(ev.clientX, ev.clientY);
      if (isToolsFaceActive() && toolGroup === null && openOuterGroupId !== null) {
        const outerHit = hitOuterSubItem(pt.x, pt.y);
        if (outerHit) {
          ev.stopPropagation();
          activateOuterToken(outerHit.token, ev.altKey);
          return;
        }
      }
      const isDragging = state.isDrag || isDragHovering;
      const maxRadius = isDragging ? WHEEL_OUTER_MAX_RADIUS : WHEEL_OUTER_RADIUS + 6;
      hit = getSectorAtPoint(pt.x, pt.y, slots.length, {
        previousIndex: activeIndex,
        innerDeadZoneRadius: 72,
        outerMaxRadius: maxRadius,
      });
      if (hit < 0 && sectorGroupEl) {
        const dist = Math.hypot(pt.x - WHEEL_CENTER, pt.y - WHEEL_CENTER);
        if (dist >= 72 && dist <= maxRadius) {
          const idxAttr = Number(sectorGroupEl.dataset.slotIndex ?? "-1");
          if (Number.isInteger(idxAttr)) hit = idxAttr;
        }
      }
    }
    if (hit < 0) return;
    const slot = slots[hit];
    if (!slot) return;
    ev.stopPropagation();
    if (
      !isSyntheticOrZeroCoord &&
      document.activeElement instanceof Element &&
      sectorsLayer.contains(document.activeElement)
    ) {
      (document.activeElement as unknown as { blur?: () => void }).blur?.();
    }
    if (
      state.mode === "convert" &&
      slot.kind === "item" &&
      ev.shiftKey &&
      !ev.altKey &&
      state.files.length > 0
    ) {
      void openBatchWithFiles(state.files).then(() => {
        if (isTauriRuntime() && !disposed) requestDismiss("open-batch");
      });
      return;
    }
    activateSlot(hit, { forceRaw: ev.altKey });
  };

  stageEl.addEventListener("pointermove", onPointerMove);
  stageEl.addEventListener("pointerleave", onStagePointerLeave);
  svgEl.addEventListener("pointermove", onPointerMove);
  svgEl.addEventListener("pointerleave", onSvgPointerLeave);
  svgEl.addEventListener("pointerdown", onSvgPointerDown);
  svgEl.addEventListener("mousedown", onSvgPointerDown);
  svgEl.addEventListener("focusin", onSectorFocusIn);
  svgEl.addEventListener("click", onSvgClick);
  outerArcLayerEl.addEventListener("focusin", onOuterArcFocusIn);
  outerArcLayerEl.addEventListener("click", onOuterArcClick);

  const onBackdropClick = (ev: MouseEvent) => {
    if (phase !== "idle" || state.isDrag || closing || heroStudioOpen) return;
    const target = ev.target;
    if (
      target instanceof Element &&
      target.closest(
        "#wheel-hub, #wheel-crop-modal, #wheel-space-preview, .wheel-top-bar, .wheel-group-bar, .wheel-mode-pill, #wheel-raw-toggle, #wheel-face-toggle, #wheel-group-toggle, .wheel-page-dots, .wheel-preview-dock, .wheel-sector-group, .wheel-outer-sub-item, .wheel-hub-face-pill",
      )
    ) {
      return;
    }
    const pt = clientToCanvasPoint(ev.clientX, ev.clientY);
    const dist = Math.hypot(pt.x - WHEEL_CENTER, pt.y - WHEEL_CENTER);
    if (dist > 176) {
      requestDismiss("backdrop-click");
    }
  };
  stageEl.addEventListener("click", onBackdropClick);

  const onWindowBlur = () => {
    // Linux/Wayland: the wheel window is created unfocusable/non-key
    // (`"focus": false, "focusable": false` in tauri.linux.conf.json), so on
    // Hyprland a blur fires spuriously right after the window is shown and
    // means nothing. Blur dismissal is a macOS concept (real key window):
    // keep Escape / backdrop-click / pointer-leave dismissal on Linux.
    if (isLinux()) return;
    if (
      isTauriRuntime() &&
      phase === "idle" &&
      !state.isDrag &&
      !heroStudioOpen &&
      !closing &&
      performance.now() - openedAtMs > 180
    ) {
      requestDismiss("window-blur");
    }
  };
  window.addEventListener("blur", onWindowBlur);

  // Hero Studio's panel signals its own teardown (`hero-studio-closed` from
  // HeroStudio.close(), the only path that removes the overlay while it is
  // open); the wheel then accepts input again.
  const handleHeroStudioClosed = (): void => {
    if (disposed || !heroStudioOpen) return;
    heroStudioOpen = false;
    const focusIdx = slots.findIndex((s) => isSlotActionable(s));
    const active = document.activeElement;
    if (focusIdx >= 0 && (active === null || active === document.body)) {
      sectorGroups[focusIdx]?.focus();
    }
  };
  window.addEventListener("hero-studio-closed", handleHeroStudioClosed);

  // Mouse wheel over any open wheel moves the selection to the next/previous sector.
  const onWheel = (ev: WheelEvent) => {
    if (disposed || closing || cropModalOpen || heroStudioOpen) return;
    if (ev.ctrlKey) return; // pinch zoom, not a wheel scroll
    if (isTextEditingTarget(ev.target) || isTextEditingTarget(document.activeElement)) return;
    if (
      ev.target instanceof Element &&
      ev.target.closest("#wheel-space-preview")
    ) {
      return; // let the scrollable text preview scroll natively
    }
    if (phase !== "idle" || slots.length === 0) return;
    const unit = ev.deltaMode === 1 ? 16 : ev.deltaMode === 2 ? WHEEL_CANVAS_SIZE : 1;
    const delta = ev.deltaY * unit;
    if (!Number.isFinite(delta) || delta === 0) return;
    ev.preventDefault();
    const direction: 1 | -1 = delta > 0 ? 1 : -1;
    if (direction !== wheelDeltaDirection) {
      wheelDeltaDirection = direction;
      wheelDeltaAccum = 0;
    }
    wheelDeltaAccum += delta;
    if (Math.abs(wheelDeltaAccum) < WHEEL_SECTOR_STEP_PX) return;
    wheelDeltaAccum = 0;
    const next = findNextActionableSlot(slots, activeIndex, direction);
    if (next >= 0) {
      setActiveIndex(next);
    }
  };
  window.addEventListener("wheel", onWheel, { passive: false });

  // Keyboard Navigation
  const onKeyDown = (ev: KeyboardEvent) => {
    // The Hero Studio panel owns the keyboard while it is open (Escape included).
    if (heroStudioOpen) return;
    if (cropModalOpen) {
      if (ev.key === "Escape") {
        ev.preventDefault();
        closeCropModal();
      } else if (ev.key === "Enter") {
        ev.preventDefault();
        void applyManualCrop();
      }
      return;
    }

    if (ev.key === "Escape") {
      ev.preventDefault();
      if (spacePreviewOpen) {
        closeSpacePreview();
      } else if (phase === "converting") {
        void cancelConversion();
      } else {
        requestDismiss("escape-key");
      }
      return;
    }

    if (phase !== "idle") return;

    if (ev.key === " " && spacePreviewOpen) {
      ev.preventDefault();
      closeSpacePreview();
      return;
    }

    if (
      !ev.repeat &&
      (ev.metaKey || ev.ctrlKey) &&
      !ev.altKey &&
      !ev.shiftKey &&
      (ev.key === "," || ev.code === "Comma")
    ) {
      ev.preventDefault();
      void openWindow("settings").then(() => {
        if (isTauriRuntime() && !disposed) {
          requestDismiss("open-settings");
        }
      });
      if (!isTauriRuntime()) {
        requestDismiss("open-settings");
      }
      return;
    }

    if (ev.key === "Tab" && !state.isDrag && !isDragHovering && state.files.length > 0) {
      ev.preventDefault();
      void toggleMode();
      return;
    }

    if (
      state.mode === "convert" &&
      !ev.repeat &&
      !ev.metaKey &&
      !ev.ctrlKey &&
      !ev.altKey &&
      (ev.key === "r" || ev.key === "R")
    ) {
      ev.preventDefault();
      toggleRawMode();
      return;
    }

    if (
      !ev.repeat &&
      !ev.metaKey &&
      !ev.ctrlKey &&
      !ev.altKey &&
      (ev.key === "t" || ev.key === "T") &&
      toolFaceAvailable()
    ) {
      ev.preventDefault();
      toggleFace();
      return;
    }

    if (
      state.mode === "convert" &&
      !ev.repeat &&
      !ev.metaKey &&
      !ev.ctrlKey &&
      !ev.altKey &&
      (ev.key === "a" || ev.key === "A") &&
      mergePdfAvailable()
    ) {
      ev.preventDefault();
      cycleMergePageSize();
      return;
    }

    if (
      !ev.repeat &&
      !ev.metaKey &&
      !ev.ctrlKey &&
      !ev.altKey &&
      (ev.key === "g" || ev.key === "G") &&
      groupByTypeAvailable()
    ) {
      ev.preventDefault();
      toggleGroupByType();
      return;
    }

    if (
      state.mode === "convert" &&
      !ev.repeat &&
      !ev.metaKey &&
      !ev.ctrlKey &&
      !ev.altKey &&
      (ev.key === "z" || ev.key === "Z") &&
      !isTextEditingTarget(ev.target) &&
      zipAvailable()
    ) {
      ev.preventDefault();
      void commitFormatConversion("ZIP");
      return;
    }

    if (slots.length === 0) return;

    if (ev.key === "ArrowRight" || ev.key === "ArrowDown") {
      ev.preventDefault();
      if ((state.isDrag || isDragHovering) && ev.repeat) return;
      const next = findNextActionableSlot(slots, activeIndex, 1);
      setActiveIndex(next);
      return;
    }

    if (ev.key === "ArrowLeft" || ev.key === "ArrowUp") {
      ev.preventDefault();
      if ((state.isDrag || isDragHovering) && ev.repeat) return;
      const prev = findNextActionableSlot(slots, activeIndex, -1);
      setActiveIndex(prev);
      return;
    }

    if (ev.key === "Enter" || ev.key === " ") {
      if (ev.key === " " && state.mode === "convert" && state.files.length > 0 && isPointerInCenterHub()) {
        ev.preventDefault();
        openSpacePreview();
        return;
      }
      if (ev.target instanceof HTMLButtonElement) {
        return;
      }
      const focusedGroup =
        ev.target instanceof Element
          ? ev.target.closest<SVGGElement>(".wheel-sector-group[data-slot-index]")
          : null;
      const targetIdx = focusedGroup
        ? Number(focusedGroup.dataset.slotIndex ?? "-1")
        : activeIndex;
      ev.preventDefault();
      if (targetIdx >= 0 && isSlotActionable(slots[targetIdx])) {
        activateSlot(targetIdx);
      }
      return;
    }

    if (/^[1-8]$/.test(ev.key)) {
      const idx = Number(ev.key) - 1;
      if (idx < slots.length && isSlotActionable(slots[idx])) {
        ev.preventDefault();
        setActiveIndex(idx);
        activateSlot(idx);
      }
    }
  };

  window.addEventListener("keydown", onKeyDown);

  // HTML5 Drag & Drop fallback (for Vite browser preview or non-native drops)
  const extractHtml5Paths = (dt: DataTransfer | null): string[] => {
    if (!dt) return [];
    const paths: string[] = [];
    for (const file of Array.from(dt.files)) {
      const withPath = file as File & { path?: string };
      paths.push(withPath.path || `/Users/demo/Desktop/${file.name}`);
    }
    return paths;
  };

  const onHtmlDragEnter = (ev: DragEvent) => {
    if (phase !== "idle") return;
    ev.preventDefault();
    if (isTauriRuntime()) return;
    isDragHovering = true;
    const paths = extractHtml5Paths(ev.dataTransfer);
    if (paths.length > 0) {
      void handleIncomingFiles(paths);
    }
  };

  const onHtmlDragOver = (ev: DragEvent) => {
    if (phase !== "idle") return;
    ev.preventDefault();
    if (ev.dataTransfer) ev.dataTransfer.dropEffect = "copy";
    if (isTauriRuntime()) return;
    isDragHovering = true;
    if (slots.length > 0) {
      const pt = clientToCanvasPoint(ev.clientX, ev.clientY);
      handleCanvasPointerMove(pt, true);
    }
  };

  const onHtmlDragLeave = (ev: DragEvent) => {
    if (isTauriRuntime()) return;
    if (!shellEl.contains(ev.relatedTarget as Node | null)) {
      isDragHovering = false;
      setActiveOuterToken(null);
      setActiveIndex(-1, { skipStep: true });
      updateCursorProximity(null, null);
    }
  };

  const onHtmlDrop = (ev: DragEvent) => {
    if (phase !== "idle" || isTauriRuntime()) return;
    ev.preventDefault();
    isDragHovering = false;
    const incoming = extractHtml5Paths(ev.dataTransfer);
    const runDrop = async () => {
      const changed = incoming.length > 0 ? await handleIncomingFiles(incoming) : false;
      if (disposed || closing || phase !== "idle" || state.mode !== "convert" || incoming.length === 0) return;
      const pt = clientToCanvasPoint(ev.clientX, ev.clientY);
      const dist = Math.hypot(pt.x - WHEEL_CENTER, pt.y - WHEEL_CENTER);
      if (isToolsFaceActive() && toolGroup === null && openOuterGroupId !== null) {
        const outerHit =
          hitOuterSubItem(pt.x, pt.y) ??
          (activeOuterToken && dist >= OUTER_ARC_INNER_R && dist <= OUTER_ARC_OUTER_R
            ? outerSubItems.find((i) => i.token === activeOuterToken) ?? null
            : null);
        if (outerHit) {
          activateOuterToken(outerHit.token);
          return;
        }
      }
      const hit = getSectorAtPoint(pt.x, pt.y, slots.length, {
        previousIndex: activeIndex,
      });
      if (hit >= 0 && slots[hit]) {
        const slot = slots[hit];
        if (slot.kind === "item" && slot.item.enabled) {
          activateSlot(hit);
        } else if (slot.kind === "more" || slot.kind === "back") {
          activateSlot(hit);
        }
      } else if (!changed && dist > 210 && state.isDrag) {
        requestDismiss("rejected-drop");
      }
    };
    void runDrop();
  };

  shellEl.addEventListener("dragenter", onHtmlDragEnter);
  shellEl.addEventListener("dragover", onHtmlDragOver);
  shellEl.addEventListener("dragleave", onHtmlDragLeave);
  shellEl.addEventListener("drop", onHtmlDrop);

  // Browser Preview Dock Handlers
  const previewDock = root.querySelector<HTMLElement>("#wheel-preview-dock");
  previewDock?.addEventListener("click", (ev) => {
    const btn = ev.target instanceof Element
      ? ev.target.closest<HTMLButtonElement>("button[data-preview]")
      : null;
    if (!btn) return;
    const mode = btn.dataset.preview;
    if (mode === "image") {
      void openWheelMode("convert", ["/Users/demo/Desktop/vacation-photo.heic"]);
    } else if (mode === "pdf12") {
      void openWheelMode("convert", ["/Users/demo/Documents/Quarterly-Report.pdf"]);
    } else if (mode === "new") {
      void openWheelMode("new", []);
    } else if (mode === "settings") {
      window.location.hash = "#settings";
    } else if (mode === "batch") {
      void openBatchWithFiles(state.files.length > 0 ? state.files : ["/Users/demo/Desktop/photo.png"]);
    }
  });

  // Tauri IPC Event Subscriptions
  const unlistenFns: Array<() => void> = [];

  void (async () => {
    const subs = await Promise.all([
      events.onWheelState((payload) => {
        if (disposed) return;
        receivedLiveState = true;
        void applyState(payload).then(() => {
          // Opened under a drag that had already entered: no further enter comes.
          if (payload.files.length === 0 && performance.now() - hoveredDragAt < 3000) {
            void adoptHoveredDrag();
          }
        });
      }),
      events.onWheelDragFiles((payload) => {
        if (!disposed && payload.files.length > 0) {
          receivedLiveState = true;
          void handleIncomingFiles(payload.files);
        }
      }),
      events.onWheelPointerMove((payload) => {
        if (disposed || closing || phase !== "idle" || slots.length === 0 || cropModalOpen || heroStudioOpen) return;
        const isDragging = state.isDrag || isDragHovering;
        const pt = windowLogicalToCanvasPoint(payload.localX, payload.localY);
        if (!isDragging && isHoveringControl) {
          const inTopBar = Boolean(topBarEl) && pt.y <= 44 && pt.x >= 50 && pt.x <= 390;
          const nearCenterHubButton = Math.hypot(pt.x - WHEEL_CENTER, pt.y - WHEEL_CENTER) <= 58;
          if (inTopBar || nearCenterHubButton) {
            setActiveIndex(-1, { skipStep: true });
            updateCursorProximity(null, null);
            return;
          }
          isHoveringControl = false;
        }
        if (
          !isDragging &&
          lastDomPointerMoveAt > 0 &&
          performance.now() - lastDomPointerMoveAt < 350
        ) {
          return;
        }
        lastMonitorPointerMoveAt = performance.now();
        lastMonitorPointerPos = { x: payload.localX, y: payload.localY };
        if (!isDragging && topBarEl && pt.y <= 44 && pt.x >= 50 && pt.x <= 390) {
          isHoveringHub = false;
          closeSpacePreview();
          setActiveOuterToken(null);
          setActiveIndex(-1, { skipStep: true });
          updateCursorProximity(null, null);
          return;
        }
        handleCanvasPointerMove(pt, isDragging);
      }),
      events.onWheelPointerRelease((payload) => {
        if (disposed || closing || phase !== "idle" || conversionInFlight || cropModalOpen || heroStudioOpen) return;
        if (lastReleaseHandledAt > 0 && performance.now() - lastReleaseHandledAt < 250) return;
        lastReleaseHandledAt = performance.now();
        isDragHovering = false;
        lastDragCoords = null;
        lastMonitorPointerPos = { x: payload.localX, y: payload.localY };
        const pt = windowLogicalToCanvasPoint(payload.localX, payload.localY);
        const dist = Math.hypot(pt.x - WHEEL_CENTER, pt.y - WHEEL_CENTER);
        if (isToolsFaceActive() && toolGroup === null && openOuterGroupId !== null) {
          const outerHit =
            hitOuterSubItem(pt.x, pt.y) ??
            (activeOuterToken && dist >= OUTER_ARC_INNER_R && dist <= OUTER_ARC_OUTER_R
              ? outerSubItems.find((i) => i.token === activeOuterToken) ?? null
              : null);
          if (outerHit) {
            activateOuterToken(outerHit.token);
            return;
          }
        }
        const outerMax = state.isDrag ? WHEEL_OUTER_MAX_RADIUS : WHEEL_OUTER_RADIUS + 14;
        let hit = getSectorAtPoint(pt.x, pt.y, slots.length, {
          previousIndex: activeIndex,
          innerDeadZoneRadius: 68,
          outerMaxRadius: outerMax,
        });
        if (hit < 0 && dist >= 68 && dist <= outerMax && activeIndex >= 0) {
          hit = activeIndex;
        }
        if (hit >= 0 && isSlotActionable(slots[hit])) {
          activateSlot(hit);
        } else if (dist > 210 || state.isDrag) {
          requestDismiss("pointer-release-outside");
        }
        // If inside dead-zone (r < 68) in non-drag mode, leave wheel open per UX spec
      }),
      events.onWheelEscape((payload) => {
        if (disposed) return;
        if (cropModalOpen) {
          closeCropModal();
        } else if (spacePreviewOpen) {
          closeSpacePreview();
        } else if (phase === "converting") {
          void cancelConversion();
        } else if (payload && payload.alreadyHidden === true) {
          resetClosedLocally();
        } else {
          requestDismiss("escape-event");
        }
      }),
      events.onWheelToggleRaw(() => {
        if (disposed || closing) return;
        toggleRawMode();
      }),
      events.onWheelToggleFace(() => {
        if (disposed || closing) return;
        toggleFace();
      }),
      events.onWheelCycleMergeSize(() => {
        if (disposed || closing) return;
        cycleMergePageSize();
      }),
      events.onWheelToggleGroup(() => {
        if (disposed || closing) return;
        toggleGroupByType();
      }),
      events.onWheelSpace(() => {
        if (disposed || closing || phase !== "idle" || cropModalOpen) return;
        if (spacePreviewOpen) {
          closeSpacePreview();
        } else if (state.mode === "convert" && state.files.length > 0 && isPointerInCenterHub()) {
          openSpacePreview();
        }
      }),
      events.onConversionProgress((payload) => {
        if (disposed || !conversionInFlight || phase !== "converting") return;
        targetPercent = Math.max(targetPercent, Math.min(99, payload.percent));
        if (payload.label) stepLabel = payload.label;
        const milestone = getProgressMilestoneBucket(payload.percent);
        if (milestone > lastAnnouncedMilestone) {
          lastAnnouncedMilestone = milestone;
          announce(
            formatProgressMilestoneAnnouncement(
              activeTargetFormat || activeActionLabel || "output",
              milestone,
              lang(),
            ),
          );
        }
      }),
      events.onConversionComplete((payload) => {
        if (disposed || !conversionInFlight || phase !== "converting") return;
        handleConversionComplete(payload);
      }),
      events.onPrefsChanged((updated) => {
        if (disposed) return;
        prefs = updated;
        updateModePillUI();
        renderSectors();
        renderHub();
      }),
      events.onTemplatesChanged(() => {
        if (disposed) return;
        void getNewFileKinds()
          .then((latestKinds) => {
            if (disposed) return;
            builtInKinds = latestKinds.kinds;
            userTemplates = latestKinds.templates;
            if (state.mode === "new" && phase === "idle") {
              renderSectors();
              renderHub();
            }
          })
          .catch(() => {});
      }),
      subscribeNativeDragDrop({
        onEnter: (paths, lx, ly) => {
          hoveredDragPaths = paths;
          hoveredDragAttempts = 0;
          hoveredDragAt = performance.now();
          if (disposed || closing || phase !== "idle") return;
          isDragHovering = true;
          lastDragCoords = { x: lx, y: ly };
          const monitorActive =
            state.isDrag || performance.now() - lastMonitorPointerMoveAt < 800;
          const needInspect = paths.length > 0 && (state.mode !== "convert" || !sameFileList(paths, state.files));
          if (!needInspect && monitorActive) return;
          void (async () => {
            if (needInspect) {
              await adoptHoveredDrag();
            }
            if (
              disposed ||
              closing ||
              phase !== "idle" ||
              !isDragHovering ||
              state.isDrag ||
              performance.now() - lastMonitorPointerMoveAt < 800
            ) {
              return;
            }
            const coords = lastDragCoords ?? { x: lx, y: ly };
            const pt = windowLogicalToCanvasPoint(coords.x, coords.y);
            handleCanvasPointerMove(pt, true);
          })();
        },
        onOver: (lx, ly) => {
          if (disposed || closing || phase !== "idle" || slots.length === 0) return;
          isDragHovering = true;
          lastDragCoords = { x: lx, y: ly };
          void adoptHoveredDrag();
          if (state.isDrag || performance.now() - lastMonitorPointerMoveAt < 800) {
            return;
          }
          const pt = windowLogicalToCanvasPoint(lx, ly);
          handleCanvasPointerMove(pt, true);
        },
        onDrop: (paths, lx, ly) => {
          hoveredDragPaths = [];
          if (disposed || closing || phase !== "idle" || conversionInFlight) return;
          if (lastReleaseHandledAt > 0 && performance.now() - lastReleaseHandledAt < 250) return;
          lastReleaseHandledAt = performance.now();
          isDragHovering = false;
          lastDragCoords = null;
          void (async () => {
            const needInspect = paths.length > 0 && (state.mode !== "convert" || !sameFileList(paths, state.files));
            const changed = needInspect ? await handleIncomingFiles(paths) : false;
            if (disposed || closing || phase !== "idle" || conversionInFlight || state.mode !== "convert" || paths.length === 0) return;
            const useMonitorPos =
              state.isDrag &&
              performance.now() - lastMonitorPointerMoveAt < 800 &&
              lastMonitorPointerPos !== null;
            const srcCoords = useMonitorPos ? lastMonitorPointerPos! : { x: lx, y: ly };
            const pt = windowLogicalToCanvasPoint(srcCoords.x, srcCoords.y);
            const dist = Math.hypot(pt.x - WHEEL_CENTER, pt.y - WHEEL_CENTER);
            if (isToolsFaceActive() && toolGroup === null && openOuterGroupId !== null) {
              const outerHit =
                hitOuterSubItem(pt.x, pt.y) ??
                (activeOuterToken && dist >= OUTER_ARC_INNER_R && dist <= OUTER_ARC_OUTER_R
                  ? outerSubItems.find((i) => i.token === activeOuterToken) ?? null
                  : null);
              if (outerHit) {
                activateOuterToken(outerHit.token);
                return;
              }
            }
            let hit = getSectorAtPoint(pt.x, pt.y, slots.length, {
              previousIndex: activeIndex,
              innerDeadZoneRadius: 68,
            });
            if (hit < 0 && dist >= 68 && dist <= WHEEL_OUTER_MAX_RADIUS && activeIndex >= 0) {
              hit = activeIndex;
            }
            if (hit >= 0 && slots[hit]) {
              const slot = slots[hit];
              if (slot.kind === "item" && slot.item.enabled) {
                activateSlot(hit);
              } else if (slot.kind === "more" || slot.kind === "back") {
                activateSlot(hit);
              } else if (state.isDrag) {
                requestDismiss("rejected-drop");
              }
            } else if (!changed && state.isDrag) {
              requestDismiss("rejected-drop");
            }
          })();
        },
        onLeave: () => {
          hoveredDragPaths = [];
          if (disposed || state.isDrag) return;
          isDragHovering = false;
          lastDragCoords = null;
          setActiveOuterToken(null);
          setActiveIndex(-1, { skipStep: true });
          updateCursorProximity(null, null);
        },
      }),
    ]);

    if (disposed) {
      subs.forEach((u) => u());
      return;
    }
    unlistenFns.push(...subs);

    const [loadedPrefs, kindsResp, initialState, eng] = await Promise.all([
      getPreferences().catch(() => null),
      getNewFileKinds().catch(() => ({ kinds: [], templates: [] })),
      getWheelState().catch(() => state),
      getEngineStatus().catch(() => null),
    ]);
    if (disposed) return;
    if (loadedPrefs) prefs = loadedPrefs;
    if (eng) {
      engines = eng;
      applyRuntimePlatformAttribute(detectRuntimePlatform(engines));
    }
    builtInKinds = kindsResp.kinds;
    userTemplates = kindsResp.templates;
    if (!receivedLiveState) {
      await applyState(initialState);
    } else {
      updateModePillUI();
      renderSectors();
      renderHub();
    }
  })();

  return () => {
    disposed = true;
    closeSpacePreview();
    closeCropModal();
    clearDwell();
    clearOuterArc();
    clearAutoClose();
    clearDismissTimer();
    clearDiagResetTimer();
    clearPulseTimer();
    stopProgressLoop();
    stopPhysicsLoop();
    hubTetherEl.style.opacity = "0";
    document.body.classList.remove("wheel-browser-preview");
    stageEl.removeEventListener("pointermove", onPointerMove);
    stageEl.removeEventListener("pointerleave", onStagePointerLeave);
    svgEl.removeEventListener("pointermove", onPointerMove);
    svgEl.removeEventListener("pointerleave", onSvgPointerLeave);
    svgEl.removeEventListener("pointerdown", onSvgPointerDown);
    svgEl.removeEventListener("mousedown", onSvgPointerDown);
    svgEl.removeEventListener("focusin", onSectorFocusIn);
    svgEl.removeEventListener("click", onSvgClick);
    outerArcLayerEl.removeEventListener("focusin", onOuterArcFocusIn);
    outerArcLayerEl.removeEventListener("click", onOuterArcClick);
    stageEl.removeEventListener("click", onBackdropClick);
    window.removeEventListener("blur", onWindowBlur);
    window.removeEventListener("hero-studio-closed", handleHeroStudioClosed);
    window.removeEventListener("wheel", onWheel);
    window.removeEventListener("keydown", onKeyDown);
    shellEl.removeEventListener("dragenter", onHtmlDragEnter);
    shellEl.removeEventListener("dragover", onHtmlDragOver);
    shellEl.removeEventListener("dragleave", onHtmlDragLeave);
    shellEl.removeEventListener("drop", onHtmlDrop);
    unlistenFns.forEach((fn) => fn());
  };
}

function findNextActionableSlot(
  slots: readonly PaginatedSlot<WheelActionItem>[],
  currentIndex: number,
  direction: 1 | -1,
): number {
  const n = slots.length;
  if (n === 0) return -1;
  const start = currentIndex < 0 ? (direction === 1 ? -1 : 0) : currentIndex;
  for (let step = 1; step <= n; step++) {
    const idx = (start + direction * step + n) % n;
    const s = slots[idx];
    if (s.kind === "more" || s.kind === "back" || s.item.enabled) {
      return idx;
    }
  }
  return -1;
}

export { extLower };
