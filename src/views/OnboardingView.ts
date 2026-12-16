import "../styles/onboarding.css";
import { normalizeLanguage, t, type TranslationKey } from "../i18n";
import { UI_ICONS } from "../icons";
import {
  escapeHtml,
  events,
  formatError,
  getPermissionsStatus,
  getPreferences,
  isTauriRuntime,
  openWindow,
  requestPermission,
} from "../ipc";
import type { AppPreferences, PermissionsStatus } from "../types";

export const ONBOARDING_COMPLETED_KEY = "flip:onboardingCompleted";

// =========================================================================
// Interactive tutorial model (FLIP 0.6.0 FirstRunWelcomeWindow parity)
// =========================================================================

export interface OnboardingTutorialTab {
  id: number;
  titleKey: TranslationKey;
  bodyKey: TranslationKey;
}

export const ONBOARDING_TUTORIAL_TABS: readonly OnboardingTutorialTab[] = [
  { id: 1, titleKey: "ob.tab1Title", bodyKey: "ob.tab1Body" },
  { id: 2, titleKey: "ob.tab2Title", bodyKey: "ob.tab2Body" },
  { id: 3, titleKey: "ob.tab3Title", bodyKey: "ob.tab3Body" },
  { id: 4, titleKey: "ob.tab4Title", bodyKey: "ob.tab4Body" },
];

export const TUTORIAL_TAB_COUNT = ONBOARDING_TUTORIAL_TABS.length;

export function clampTutorialTab(index: number, total: number = TUTORIAL_TAB_COUNT): number {
  if (total <= 0 || !Number.isFinite(index)) return 0;
  return Math.min(Math.max(Math.trunc(index), 0), total - 1);
}

export function nextTutorialTab(current: number, total: number = TUTORIAL_TAB_COUNT): number {
  if (total <= 0) return 0;
  return (clampTutorialTab(current, total) + 1) % total;
}

export function prevTutorialTab(current: number, total: number = TUTORIAL_TAB_COUNT): number {
  if (total <= 0) return 0;
  return (clampTutorialTab(current, total) - 1 + total) % total;
}

/** Keyboard target for the tablist: arrows wrap, Home/End jump, other keys return null. */
export function tutorialTabForKey(
  key: string,
  current: number,
  total: number = TUTORIAL_TAB_COUNT,
): number | null {
  if (total <= 0) return null;
  switch (key) {
    case "ArrowLeft":
      return prevTutorialTab(current, total);
    case "ArrowRight":
      return nextTutorialTab(current, total);
    case "Home":
      return 0;
    case "End":
      return total - 1;
    default:
      return null;
  }
}

export function permissionsSatisfied(
  perms: Pick<PermissionsStatus, "accessibility" | "automationFinder">,
): boolean {
  return Boolean(perms.accessibility) && perms.automationFinder === "granted";
}

export type TutorialPrimaryAction = "next" | "permissions" | "finish";

/**
 * Main button of the tutorial:
 * - non-last card -> "next" (label ob.next, advances to the next card)
 * - last card -> "finish" when permissions are already granted (label ob.finish),
 *   otherwise "permissions" (label ob.next, opens the existing permissions step)
 */
export function tutorialPrimaryAction(
  tabIndex: number,
  perms: Pick<PermissionsStatus, "accessibility" | "automationFinder">,
  total: number = TUTORIAL_TAB_COUNT,
): TutorialPrimaryAction {
  const index = clampTutorialTab(tabIndex, total);
  if (index < total - 1) return "next";
  return permissionsSatisfied(perms) ? "finish" : "permissions";
}

// =========================================================================
// Mini-wheel illustration (inline SVG, one visual state per card)
// =========================================================================

const MINI_WHEEL_VIEWBOX = 160;
const MINI_WHEEL_CENTER = MINI_WHEEL_VIEWBOX / 2;
const MINI_WHEEL_SECTORS = 8;
const MINI_WHEEL_OUTER_RADIUS = 52;
const MINI_WHEEL_INNER_RADIUS = 21;
const MINI_WHEEL_SECTOR_GAP_DEG = 3;
const MINI_WHEEL_HIGHLIGHT = "#FF7A18";
const TUTORIAL_KEY_BADGES = ["R", "T", "A", "G", "Z"] as const;

function polarPoint(
  cx: number,
  cy: number,
  radius: number,
  degrees: number,
): { x: number; y: number } {
  const rad = (degrees * Math.PI) / 180;
  return { x: cx + radius * Math.cos(rad), y: cy + radius * Math.sin(rad) };
}

function round2(value: number): number {
  return Math.round(value * 100) / 100;
}

function sectorPath(startDeg: number, endDeg: number): string {
  const c = MINI_WHEEL_CENTER;
  const outerStart = polarPoint(c, c, MINI_WHEEL_OUTER_RADIUS, startDeg);
  const outerEnd = polarPoint(c, c, MINI_WHEEL_OUTER_RADIUS, endDeg);
  const innerEnd = polarPoint(c, c, MINI_WHEEL_INNER_RADIUS, endDeg);
  const innerStart = polarPoint(c, c, MINI_WHEEL_INNER_RADIUS, startDeg);
  const large = endDeg - startDeg > 180 ? 1 : 0;
  return [
    `M${round2(outerStart.x)} ${round2(outerStart.y)}`,
    `A${MINI_WHEEL_OUTER_RADIUS} ${MINI_WHEEL_OUTER_RADIUS} 0 ${large} 1 ${round2(outerEnd.x)} ${round2(outerEnd.y)}`,
    `L${round2(innerEnd.x)} ${round2(innerEnd.y)}`,
    `A${MINI_WHEEL_INNER_RADIUS} ${MINI_WHEEL_INNER_RADIUS} 0 ${large} 0 ${round2(innerStart.x)} ${round2(innerStart.y)}`,
    "Z",
  ].join(" ");
}

/**
 * Tab 1: one sector lights up (simulated hover/drop) with a cursor.
 * Tab 2: pressure/hold ring around the wheel.
 * Tab 3: R/T/A/G/Z key badges around the sectors.
 * Tab 4: hub preview state (Space pill + clipboard chip are HTML overlays).
 */
export function buildTutorialWheelSvg(tabIndex: number): string {
  const card = clampTutorialTab(tabIndex) + 1;
  const sectorSpan = 360 / MINI_WHEEL_SECTORS;
  const sectors = Array.from({ length: MINI_WHEEL_SECTORS }, (_, i) => {
    const center = -90 + i * sectorSpan;
    const start = center - sectorSpan / 2 + MINI_WHEEL_SECTOR_GAP_DEG;
    const end = center + sectorSpan / 2 - MINI_WHEEL_SECTOR_GAP_DEG;
    const lit = card === 1 && i === 1;
    const cls = lit ? "tutorial-wheel-sector is-lit" : "tutorial-wheel-sector";
    return `<path class="${cls}" d="${sectorPath(start, end)}"${
      lit ? ` fill="${MINI_WHEEL_HIGHLIGHT}"` : ""
    }/>`;
  }).join("");

  let extras = "";
  if (card === 1) {
    const drop = polarPoint(
      MINI_WHEEL_CENTER,
      MINI_WHEEL_CENTER,
      (MINI_WHEEL_OUTER_RADIUS + MINI_WHEEL_INNER_RADIUS) / 2,
      -45,
    );
    extras = `
      <circle class="tutorial-wheel-drop" cx="${round2(drop.x)}" cy="${round2(drop.y)}" r="4.5"/>
      <g class="tutorial-wheel-cursor" transform="translate(110 28)">
        <path d="M0 0 L0 15 L4 11.5 L7 17 L9.6 15.8 L6.6 10.4 L11 10.4 Z"/>
      </g>`;
  } else if (card === 2) {
    extras = `
      <circle class="tutorial-wheel-hold-track" cx="${MINI_WHEEL_CENTER}" cy="${MINI_WHEEL_CENTER}" r="63"/>
      <circle class="tutorial-wheel-hold-ring" cx="${MINI_WHEEL_CENTER}" cy="${MINI_WHEEL_CENTER}" r="63"/>`;
  } else if (card === 3) {
    const radius = 68;
    extras = TUTORIAL_KEY_BADGES.map((letter, i) => {
      const angle = -90 + i * (360 / TUTORIAL_KEY_BADGES.length);
      const p = polarPoint(MINI_WHEEL_CENTER, MINI_WHEEL_CENTER, radius, angle);
      return `<g class="tutorial-wheel-key"><circle cx="${round2(p.x)}" cy="${round2(p.y)}" r="10"/><text x="${round2(p.x)}" y="${round2(p.y)}" text-anchor="middle" dominant-baseline="central">${letter}</text></g>`;
    }).join("");
  } else if (card === 4) {
    extras = `<circle class="tutorial-wheel-hub-ring" cx="${MINI_WHEEL_CENTER}" cy="${MINI_WHEEL_CENTER}" r="15"/>`;
  }

  return `<svg class="tutorial-wheel-svg" viewBox="0 0 ${MINI_WHEEL_VIEWBOX} ${MINI_WHEEL_VIEWBOX}" width="${MINI_WHEEL_VIEWBOX}" height="${MINI_WHEEL_VIEWBOX}" aria-hidden="true">
    <circle class="tutorial-wheel-track" cx="${MINI_WHEEL_CENTER}" cy="${MINI_WHEEL_CENTER}" r="${MINI_WHEEL_OUTER_RADIUS + 7}"/>
    ${sectors}
    <circle class="tutorial-wheel-hub" cx="${MINI_WHEEL_CENTER}" cy="${MINI_WHEEL_CENTER}" r="15"/>
    ${extras}
  </svg>`;
}

// =========================================================================
// View
// =========================================================================

type OnboardingScreen = "tutorial" | "permissions";

export function mountOnboardingView(root: HTMLElement): () => void {
  document.documentElement.dataset.route = "onboarding";
  document.documentElement.dataset.tauri = isTauriRuntime() ? "1" : "0";

  let disposed = false;
  let screen: OnboardingScreen = "tutorial";
  let tutorialTab = 0;
  let prefs: AppPreferences | null = null;
  let permError = "";
  let perms: PermissionsStatus = {
    accessibility: false,
    automationFinder: "not_determined",
    inputMonitoring: false,
  };

  const lang = () => normalizeLanguage(prefs?.language);

  function tutorialHtml(l: ReturnType<typeof lang>, activeTab: number): string {
    const card = ONBOARDING_TUTORIAL_TABS[activeTab];
    const tabsHtml = ONBOARDING_TUTORIAL_TABS.map((tab, i) => {
      const selected = i === activeTab;
      return `<button type="button" role="tab" id="ob-tab-${tab.id}" class="tutorial-tab${
        selected ? " is-active" : ""
      }" data-tutorial-tab="${i}" aria-selected="${selected ? "true" : "false"}" aria-controls="ob-tabpanel" tabindex="${
        selected ? 0 : -1
      }">
        <span class="tutorial-tab-label">${escapeHtml(t(l, tab.titleKey))}</span>
      </button>`;
    }).join("");

    const spaceChip =
      card.id === 4
        ? `<span class="tutorial-wheel-chip tutorial-wheel-space"><span class="tutorial-wheel-space-dot"></span>${escapeHtml(
            t(l, "settings.shortcuts.presetSpace"),
          )}</span>
           <span class="tutorial-wheel-chip tutorial-wheel-clip">${UI_ICONS.clipboard}</span>`
        : "";

    return `
      <div class="tutorial">
        <div class="tutorial-tabs" role="tablist" aria-labelledby="onboarding-title">
          ${tabsHtml}
        </div>
        <div class="tutorial-panel" role="tabpanel" id="ob-tabpanel" aria-labelledby="ob-tab-${card.id}" tabindex="0" data-tauri-drag-region="deep">
          <div class="tutorial-wheel tutorial-wheel--tab${card.id}" data-tutorial-wheel="${card.id}">
            ${buildTutorialWheelSvg(activeTab)}
            ${spaceChip}
          </div>
          <div class="tutorial-copy">
            <h1>${escapeHtml(t(l, card.titleKey))}</h1>
            <p>${escapeHtml(t(l, card.bodyKey))}</p>
          </div>
        </div>
      </div>
    `;
  }

  function permissionsHtml(
    l: ReturnType<typeof lang>,
    axGranted: boolean,
    autoGranted: boolean,
    autoLabel: string,
  ): string {
    return `
      <div class="onboarding-hero">
        <div class="onboarding-step-label">${escapeHtml(t(l, "ob.step3Badge"))}</div>
        <h1>${escapeHtml(t(l, "ob.step3Title"))}</h1>
        <p>${escapeHtml(t(l, "ob.step3Body"))}</p>
        <div class="settings-group">
          <div class="setting-row">
            <div class="setting-row-copy">
              <div class="setting-label">
                <span>${escapeHtml(t(l, "ob.axLabel"))}</span>
                <span class="status-inline ${axGranted ? "is-ok" : "is-warn"}"><span class="status-dot"></span>${escapeHtml(axGranted ? t(l, "settings.engines.granted") : t(l, "ob.required"))}</span>
              </div>
              <div class="setting-desc">${escapeHtml(t(l, "ob.axDesc"))}</div>
            </div>
            <div class="onboarding-perm-actions">
              ${axGranted ? "" : `<button type="button" class="btn btn-primary btn-sm" id="ob-grant-ax">${escapeHtml(t(l, "settings.engines.grantBtn"))}</button>`}
              <button type="button" class="btn btn-sm" id="ob-open-ax">${escapeHtml(t(l, "ob.systemSettings"))}</button>
            </div>
          </div>
          <div class="setting-row">
            <div class="setting-row-copy">
              <div class="setting-label">
                <span>${escapeHtml(t(l, "ob.autoLabel"))}</span>
                <span class="status-inline ${autoGranted ? "is-ok" : "is-warn"}"><span class="status-dot"></span>${escapeHtml(autoLabel)}</span>
              </div>
              <div class="setting-desc">${escapeHtml(t(l, "ob.autoDesc"))}</div>
            </div>
            <div class="onboarding-perm-actions">
              <button type="button" class="btn btn-sm" id="ob-open-auto">${escapeHtml(t(l, "ob.systemSettings"))}</button>
            </div>
          </div>
        </div>
        <div class="setting-desc">${t(l, "ob.limitedHint")}</div>
        ${permError ? `<div class="status-pill is-bad onboarding-error-pill"><span class="status-dot"></span>${escapeHtml(permError)}</div>` : ""}
      </div>
    `;
  }

  function render(): void {
    const l = lang();
    const activeTab = clampTutorialTab(tutorialTab);
    const axGranted = perms.accessibility;
    const autoGranted = perms.automationFinder === "granted";
    const autoLabel =
      perms.automationFinder === "granted"
        ? t(l, "settings.engines.granted")
        : perms.automationFinder === "not_determined"
          ? t(l, "settings.engines.notDetermined")
          : perms.automationFinder === "denied"
            ? t(l, "settings.engines.denied")
            : perms.automationFinder === "unknown"
              ? t(l, "settings.engines.unknown")
              : perms.automationFinder;

    const contentHtml =
      screen === "tutorial"
        ? tutorialHtml(l, activeTab)
        : permissionsHtml(l, axGranted, autoGranted, autoLabel);

    const pipCount = TUTORIAL_TAB_COUNT + 1;
    const activePip = screen === "tutorial" ? activeTab : TUTORIAL_TAB_COUNT;
    const pipsHtml = Array.from(
      { length: pipCount },
      (_, i) => `<div class="step-pip ${i <= activePip ? "is-active" : ""}"></div>`,
    ).join("");

    let backBtn = "";
    let primaryBtn = "";
    if (screen === "tutorial") {
      if (activeTab > 0) {
        backBtn = `<button type="button" class="btn" id="ob-back">${escapeHtml(t(l, "ob.back"))}</button>`;
      }
      const action = tutorialPrimaryAction(activeTab, perms);
      if (action === "finish") {
        primaryBtn = `<button type="button" class="btn btn-primary" id="ob-finish">${escapeHtml(t(l, "ob.finish"))}</button>`;
      } else {
        primaryBtn = `<button type="button" class="btn btn-primary" id="ob-next">${escapeHtml(t(l, "ob.next"))}</button>`;
      }
    } else {
      backBtn = `<button type="button" class="btn" id="ob-back">${escapeHtml(t(l, "ob.back"))}</button>`;
      primaryBtn = `<button type="button" class="btn btn-primary" id="ob-finish">${escapeHtml(t(l, "ob.finish"))}</button>`;
    }

    root.innerHTML = `
      <div class="onboarding-shell" data-tauri-drag-region="deep">
        <div class="onboarding-card">
          <div class="onboarding-header">
            <div class="onboarding-brand">
              <span class="brand-mark-svg">${UI_ICONS.flipMark}</span>
              <div>
                <div class="onboarding-title" id="onboarding-title">${escapeHtml(t(l, "ob.welcomeTitle"))}</div>
                <div class="brand-sub">${escapeHtml(t(l, "ob.welcomeSub"))}</div>
              </div>
            </div>
            <button type="button" class="btn btn-sm" id="ob-refresh" aria-label="${escapeHtml(t(l, "common.refresh"))}">${UI_ICONS.refresh}</button>
          </div>

          <div class="step-indicators">
            ${pipsHtml}
          </div>

          ${contentHtml}

          <div class="onboarding-footer">
            <button type="button" class="btn" id="ob-skip">${escapeHtml(t(l, "ob.skipLimited"))}</button>
            <div class="onboarding-footer-nav">
              ${backBtn}
              ${primaryBtn}
            </div>
          </div>
        </div>
      </div>
    `;

    root.querySelector("#ob-refresh")?.addEventListener("click", () => void refreshPerms());

    root.querySelectorAll<HTMLButtonElement>(".tutorial-tab").forEach((tabBtn) => {
      tabBtn.addEventListener("click", () => {
        const index = Number(tabBtn.dataset.tutorialTab);
        tutorialTab = clampTutorialTab(index);
        render();
      });
    });

    const tablist = root.querySelector(".tutorial-tabs");
    tablist?.addEventListener("keydown", (event: Event) => {
      const key = (event as KeyboardEvent).key;
      const target = tutorialTabForKey(key, tutorialTab, TUTORIAL_TAB_COUNT);
      if (target === null) return;
      event.preventDefault();
      tutorialTab = target;
      render();
      root.querySelector<HTMLElement>(`.tutorial-tab[data-tutorial-tab="${target}"]`)?.focus();
    });

    root.querySelector("#ob-grant-ax")?.addEventListener("click", async () => {
      try {
        permError = "";
        perms = await requestPermission("accessibility_prompt");
      } catch (err) {
        permError = formatError(err);
      }
      if (!disposed) render();
    });
    root.querySelector("#ob-open-ax")?.addEventListener("click", async () => {
      try {
        permError = "";
        perms = await requestPermission("open_accessibility");
      } catch (err) {
        permError = formatError(err);
      }
      if (!disposed) render();
    });
    root.querySelector("#ob-open-auto")?.addEventListener("click", async () => {
      try {
        permError = "";
        perms = await requestPermission("open_automation");
      } catch (err) {
        permError = formatError(err);
      }
      if (!disposed) render();
    });
    root.querySelector("#ob-back")?.addEventListener("click", () => {
      if (screen === "permissions") {
        screen = "tutorial";
        tutorialTab = TUTORIAL_TAB_COUNT - 1;
      } else {
        tutorialTab = prevTutorialTab(tutorialTab, TUTORIAL_TAB_COUNT);
      }
      render();
    });
    root.querySelector("#ob-next")?.addEventListener("click", () => {
      if (screen !== "tutorial") return;
      const action = tutorialPrimaryAction(tutorialTab, perms);
      if (action === "permissions") {
        screen = "permissions";
      } else if (action === "next") {
        tutorialTab = nextTutorialTab(tutorialTab, TUTORIAL_TAB_COUNT);
      }
      render();
    });
    root.querySelector("#ob-skip")?.addEventListener("click", () => finishOnboarding());
    root.querySelector("#ob-finish")?.addEventListener("click", () => finishOnboarding());
  }

  function finishOnboarding(): void {
    try {
      localStorage.setItem(ONBOARDING_COMPLETED_KEY, "true");
    } catch {
      // ignore storage errors
    }
    void openWindow("settings");
  }

  async function refreshPerms(): Promise<void> {
    const [p, perm] = await Promise.all([
      getPreferences().catch(() => null),
      getPermissionsStatus().catch(() => perms),
    ]);
    if (disposed) return;
    if (p) prefs = p;
    perms = perm;
    render();
  }

  let unlistenPrefs: (() => void) | null = null;
  void events.onPrefsChanged((updated) => {
    if (!disposed) {
      prefs = updated;
      render();
    }
  }).then((fn) => {
    if (disposed) fn();
    else unlistenPrefs = fn;
  });

  render();
  void refreshPerms();

  return () => {
    disposed = true;
    if (unlistenPrefs) unlistenPrefs();
  };
}
