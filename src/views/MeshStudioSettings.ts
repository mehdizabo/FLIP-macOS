import { escapeHtml, formatError } from "../ipc";
import { t, type TranslationKey } from "../i18n";
import { UI_ICONS } from "../icons";
import {
  getMeshStudioStatus,
  installMeshStudioComponent,
  MESH_STUDIO_COMPONENTS,
  openMeshStudio,
  type MeshStudioComponent,
  type MeshStudioStatus,
} from "../meshStudioIpc";
import type { AppLanguage, RuntimePlatform } from "../types";
import { appPlatform } from "../ipc";

export { MESH_STUDIO_COMPONENTS };

const COMPONENT_LABEL_KEYS: Record<MeshStudioComponent, TranslationKey> = {
  tripo: "settings.meshstudio.tripoLabel",
  curio: "settings.meshstudio.curioLabel",
  multiview: "settings.meshstudio.multiviewLabel",
  upscale: "settings.meshstudio.upscaleLabel",
  trellis: "settings.meshstudio.trellisLabel",
};

const COMPONENT_DESC_KEYS: Record<MeshStudioComponent, TranslationKey> = {
  tripo: "settings.meshstudio.tripoDesc",
  curio: "settings.meshstudio.curioDesc",
  multiview: "settings.meshstudio.multiviewDesc",
  upscale: "settings.meshstudio.upscaleDesc",
  trellis: "settings.meshstudio.trellisDesc",
};

const COMPONENT_DETAIL_KEYS: Record<MeshStudioComponent, TranslationKey> = {
  tripo: "settings.meshstudio.tripoDetail",
  curio: "settings.meshstudio.curioDetail",
  multiview: "settings.meshstudio.multiviewDetail",
  upscale: "settings.meshstudio.upscaleDetail",
  trellis: "settings.meshstudio.trellisDetail",
};

const getPlatformPrerequisites = (platform: RuntimePlatform): ReadonlyArray<{
  id: "uv" | "swift" | "cargo";
  labelKey: TranslationKey;
  aliases: readonly string[];
  macos_only?: boolean;
}> => {
  const all: ReadonlyArray<{
    id: "uv" | "swift" | "cargo";
    labelKey: TranslationKey;
    aliases: readonly string[];
    macos_only?: boolean;
  }> = [
  {
    id: "uv",
    labelKey: "settings.meshstudio.prereqUv",
    aliases: ["uv"],
  },
  {
    id: "swift",
    labelKey: "settings.meshstudio.prereqSwift",
    aliases: ["swift", "swiftc", "xcode"],
    macos_only: true,
  },
  {
    id: "cargo",
    labelKey: "settings.meshstudio.prereqCargo",
    aliases: ["cargo", "rust", "rustc"],
  },
  ];
  // Swift/Xcode are macOS-only prerequisites; hide them on Linux.
  return platform === "linux" ? all.filter((entry) => !entry.macos_only) : all;
};

const PREREQUISITES = getPlatformPrerequisites("macos");

export function meshStudioComponentLabelKey(component: MeshStudioComponent): TranslationKey {
  return COMPONENT_LABEL_KEYS[component];
}

export function meshStudioComponentDescKey(component: MeshStudioComponent): TranslationKey {
  return COMPONENT_DESC_KEYS[component];
}

export function meshStudioComponentDetailKey(component: MeshStudioComponent): TranslationKey {
  return COMPONENT_DETAIL_KEYS[component];
}

export function meshStudioComponentReady(
  status: MeshStudioStatus | null,
  component: MeshStudioComponent,
): boolean {
  return status ? status[component] : false;
}

export function meshStudioReadyCount(status: MeshStudioStatus | null): number {
  return MESH_STUDIO_COMPONENTS.filter((component) => meshStudioComponentReady(status, component))
    .length;
}

export function meshStudioBusyComponent(
  status: MeshStudioStatus | null,
  pending: MeshStudioComponent | null,
): MeshStudioComponent | null {
  return pending ?? status?.installing ?? null;
}

export function meshStudioCanInstall(
  status: MeshStudioStatus | null,
  component: MeshStudioComponent,
  pending: MeshStudioComponent | null,
): boolean {
  if (!status || status[component]) return false;
  return meshStudioBusyComponent(status, pending) === null;
}

export function meshStudioPrerequisitePresent(
  status: MeshStudioStatus | null,
  tool: "uv" | "swift" | "cargo",
  platform: RuntimePlatform = "macos",
): boolean {
  if (!status) return false;
  const prereqs = getPlatformPrerequisites(platform);
  const prereq = prereqs.find((entry) => entry.id === tool);
  if (!prereq) return false;
  if (prereq.macos_only && platform !== "macos") return true;
  const missing = status.missingTools.map((entry) => entry.trim().toLowerCase());
  if (missing.length === 0) return true;
  return !missing.some((entry) =>
    prereq.aliases.some((alias) => entry === alias || entry.startsWith(`${alias} `)),
  );
}

export function meshStudioExtraMissingTools(status: MeshStudioStatus | null): string[] {
  if (!status) return [];
  // Component flags and Blender have their own rows; only report genuinely unknown tools here.
  const known = new Set<string>([
    ...PREREQUISITES.flatMap((entry) => entry.aliases),
    ...MESH_STUDIO_COMPONENTS,
    "blender",
  ]);
  return status.missingTools.filter((tool) => {
    const norm = tool.trim().toLowerCase();
    if (!norm) return false;
    for (const alias of known) {
      if (norm === alias || norm.startsWith(`${alias} `)) return false;
    }
    return true;
  });
}

type MeshStudioSettingsState = {
  platform: RuntimePlatform;
  status: MeshStudioStatus | null;
  loading: boolean;
  attempted: boolean;
  pending: MeshStudioComponent | null;
  confirming: MeshStudioComponent | null;
  opening: boolean;
  error: string | null;
  installedNotice: MeshStudioComponent | null;
};

const CONFIRM_OVERLAY_STYLE =
  "position:fixed;inset:0;z-index:2000;display:flex;align-items:center;justify-content:center;padding:24px;background:rgba(0,0,0,0.42);";

const CONFIRM_DIALOG_STYLE =
  "width:min(420px,100%);padding:20px;background:var(--bg-group,#fff);border:1px solid var(--group-border,rgba(0,0,0,0.08));border-radius:var(--radius-group,10px);box-shadow:0 24px 64px rgba(0,0,0,0.35);color:var(--text-primary,inherit);";

function trapDialogFocus(dialog: HTMLElement, ev: KeyboardEvent): void {
  const focusables = Array.from(
    dialog.querySelectorAll<HTMLElement>("button:not([disabled])"),
  );
  if (focusables.length === 0) return;
  const active = typeof document !== "undefined" ? document.activeElement : null;
  const index = active ? focusables.indexOf(active as HTMLElement) : -1;
  const step = ev.shiftKey ? -1 : 1;
  const next = focusables[(index + step + focusables.length) % focusables.length];
  ev.preventDefault();
  next?.focus();
}

export type MeshStudioSettingsController = {
  render(lang: AppLanguage): string;
  bind(root: HTMLElement): void;
  ensureLoaded(): void;
  dispose(): void;
};

export type MeshStudioApi = {
  getMeshStudioStatus: () => Promise<MeshStudioStatus>;
  installMeshStudioComponent: (component: MeshStudioComponent) => Promise<MeshStudioStatus>;
  openMeshStudio: () => Promise<void>;
};

const meshStudioApi: MeshStudioApi = {
  getMeshStudioStatus,
  installMeshStudioComponent,
  openMeshStudio,
};

export function createMeshStudioSettings(
  onChange: () => void,
  api: MeshStudioApi = meshStudioApi,
): MeshStudioSettingsController {
  const state: MeshStudioSettingsState = {
    platform: "macos",
    status: null,
    loading: false,
    attempted: false,
    pending: null,
    confirming: null,
    opening: false,
    error: null,
    installedNotice: null,
  };
  let disposed = false;
  let pendingFocus = false;
  let restoreFocusTo: MeshStudioComponent | null = null;

  const notify = () => {
    if (!disposed) onChange();
  };

  async function loadStatus(force = false): Promise<void> {
    if (disposed || state.loading) return;
    if (!force && (state.attempted || state.status)) return;
    state.attempted = true;
    state.loading = true;
    state.error = null;
    notify();
    try {
      state.platform = await appPlatform().catch(() => state.platform);
      if (disposed) return;
      const next = await api.getMeshStudioStatus();
      if (disposed) return;
      state.status = next;
      if (state.confirming !== null && meshStudioComponentReady(next, state.confirming)) {
        state.confirming = null;
      }
    } catch (err) {
      if (disposed) return;
      state.error = formatError(err);
    } finally {
      if (!disposed) {
        state.loading = false;
        notify();
      }
    }
  }

  function requestInstall(component: MeshStudioComponent): void {
    if (disposed || state.confirming !== null) return;
    if (meshStudioBusyComponent(state.status, state.pending) !== null) return;
    if (meshStudioComponentReady(state.status, component)) return;
    state.confirming = component;
    pendingFocus = true;
    notify();
  }

  function cancelInstall(): void {
    const component = state.confirming;
    if (component === null) return;
    state.confirming = null;
    restoreFocusTo = component;
    notify();
  }

  async function confirmInstall(): Promise<void> {
    const component = state.confirming;
    if (component === null || disposed) return;
    state.confirming = null;
    if (
      meshStudioBusyComponent(state.status, state.pending) !== null ||
      meshStudioComponentReady(state.status, component)
    ) {
      notify();
      return;
    }

    state.pending = component;
    state.error = null;
    state.installedNotice = null;
    notify();
    try {
      const next = await api.installMeshStudioComponent(component);
      if (disposed) return;
      state.status = next;
      state.installedNotice = component;
    } catch (err) {
      if (disposed) return;
      state.error = formatError(err);
    } finally {
      if (!disposed) {
        state.pending = null;
        notify();
      }
    }
  }

  async function runOpen(): Promise<void> {
    if (disposed || state.opening || meshStudioBusyComponent(state.status, state.pending)) return;
    state.opening = true;
    state.error = null;
    notify();
    try {
      await api.openMeshStudio();
    } catch (err) {
      if (!disposed) state.error = formatError(err);
    } finally {
      if (!disposed) {
        state.opening = false;
        notify();
      }
    }
  }

  function renderStatusBadge(_lang: AppLanguage, ok: boolean, label: string): string {
    return `<span class="status-inline ${ok ? "is-ok" : "is-warn"}"><span class="status-dot"></span>${escapeHtml(label)}</span>`;
  }

  function renderConfirmModal(lang: AppLanguage): string {
    const component = state.confirming;
    if (component === null) return "";
    const name = t(lang, COMPONENT_LABEL_KEYS[component]);
    return `
      <div class="meshstudio-confirm-overlay" id="meshstudio-confirm-overlay" style="${CONFIRM_OVERLAY_STYLE}">
        <div class="meshstudio-confirm settings-group" id="meshstudio-confirm-dialog" role="dialog" aria-modal="true" aria-labelledby="meshstudio-confirm-title" aria-describedby="meshstudio-confirm-detail" tabindex="-1" style="${CONFIRM_DIALOG_STYLE}">
          <h3 class="meshstudio-confirm-title" id="meshstudio-confirm-title">${escapeHtml(
            t(lang, "settings.meshstudio.installConfirmTitle", { name }),
          )}</h3>
          <p class="meshstudio-confirm-detail" id="meshstudio-confirm-detail">${escapeHtml(
            t(lang, COMPONENT_DETAIL_KEYS[component]),
          )}</p>
          <div class="meshstudio-confirm-actions" style="display:flex;justify-content:flex-end;gap:8px;margin-top:16px;">
            <button type="button" class="btn btn-sm" id="meshstudio-confirm-cancel">${escapeHtml(
              t(lang, "common.cancel"),
            )}</button>
            <button type="button" class="btn btn-primary btn-sm" id="meshstudio-confirm-accept">${escapeHtml(
              t(lang, "settings.meshstudio.install"),
            )}</button>
          </div>
        </div>
      </div>
    `;
  }

  function render(lang: AppLanguage): string {
    const status = state.status;
    const readyCount = meshStudioReadyCount(status);
    const busy = meshStudioBusyComponent(status, state.pending);

    const overviewBadge = status
      ? renderStatusBadge(
          lang,
          readyCount === MESH_STUDIO_COMPONENTS.length,
          t(lang, "settings.meshstudio.readyCount", {
            ready: readyCount,
            total: MESH_STUDIO_COMPONENTS.length,
          }),
        )
      : "";

    const componentRows = MESH_STUDIO_COMPONENTS.map((component) => {
      const ready = meshStudioComponentReady(status, component);
      const installing = busy === component;
      const canInstall = meshStudioCanInstall(status, component, state.pending);
      const name = escapeHtml(t(lang, COMPONENT_LABEL_KEYS[component]));
      return `
        <div class="setting-row-block meshstudio-component" data-meshstudio-component="${component}">
          <div class="engine-install-row-head">
            <div class="setting-row-copy">
              <div class="setting-label">
                <span>${name}</span>
                ${renderStatusBadge(
                  lang,
                  ready,
                  ready
                    ? t(lang, "settings.meshstudio.installed")
                    : t(lang, "settings.meshstudio.notInstalled"),
                )}
              </div>
              <div class="setting-desc">${escapeHtml(t(lang, COMPONENT_DESC_KEYS[component]))}</div>
              <div class="setting-desc">${escapeHtml(t(lang, COMPONENT_DETAIL_KEYS[component]))}</div>
            </div>
            <div class="setting-row-actions">
              ${
                ready
                  ? ""
                  : `<button type="button" class="btn btn-primary btn-sm" data-meshstudio-install="${component}" ${canInstall && state.confirming === null ? "" : "disabled"}>${escapeHtml(
                      installing
                        ? t(lang, "settings.meshstudio.installing")
                        : t(lang, "settings.meshstudio.install"),
                    )}</button>`
              }
            </div>
          </div>
          ${
            state.installedNotice === component && ready
              ? `<div class="engine-install-result">${renderStatusBadge(lang, true, t(lang, "settings.meshstudio.installDone", { name }))}</div>`
              : ""
          }
        </div>
      `;
    }).join("");

    const prereqRows = getPlatformPrerequisites(state.platform).map((prereq) => {
      const present = meshStudioPrerequisitePresent(status, prereq.id, state.platform);
      return `
        <div class="meshstudio-prereq-row">
          <span class="meshstudio-prereq-name">${escapeHtml(t(lang, prereq.labelKey))}</span>
          ${
            status
              ? renderStatusBadge(
                  lang,
                  present,
                  present
                    ? t(lang, "settings.meshstudio.prereqFound")
                    : t(lang, "settings.meshstudio.prereqMissing"),
                )
              : ""
          }
        </div>
      `;
    }).join("");

    const extraMissing = meshStudioExtraMissingTools(status)
      .map(
        (tool) =>
          `<span class="code-chip meshstudio-tool-chip">${escapeHtml(tool)}</span>`,
      )
      .join("");

    const blenderReady = Boolean(status?.blender);

    return `
      <section class="settings-section">
        <div class="settings-section-header">
          <h2 class="settings-section-title">${escapeHtml(t(lang, "settings.meshstudio.overviewTitle"))}</h2>
          <button type="button" class="btn btn-sm" id="btn-meshstudio-refresh" ${state.loading ? "disabled" : ""}>${UI_ICONS.refresh}<span>${escapeHtml(t(lang, "common.refresh"))}</span></button>
        </div>
        <div class="settings-group">
          <div class="setting-row-block meshstudio-overview">
            <div class="engine-install-row-head">
              <div class="setting-row-copy">
                <div class="setting-label">
                  <span>Mesh Studio</span>
                  ${overviewBadge}
                </div>
                <div class="setting-desc">${escapeHtml(t(lang, "settings.meshstudio.intro"))}</div>
                ${
                  busy
                    ? `<div class="setting-desc">${escapeHtml(
                        t(lang, "settings.meshstudio.installingName", {
                          name: t(lang, COMPONENT_LABEL_KEYS[busy]),
                        }),
                      )}</div>`
                    : ""
                }
              </div>
              <div class="setting-row-actions">
                <button type="button" class="btn btn-sm" id="btn-meshstudio-open" ${state.opening || busy || !status ? "disabled" : ""}>
                  ${escapeHtml(
                    state.opening
                      ? t(lang, "settings.meshstudio.opening")
                      : t(lang, "settings.meshstudio.open"),
                  )}
                </button>
              </div>
            </div>
            ${
              state.loading
                ? `<div class="engine-install-result">${renderStatusBadge(lang, false, t(lang, "settings.meshstudio.loading"))}</div>`
                : ""
            }
            ${
              state.error
                ? `<div class="engine-install-result meshstudio-error" role="alert">${renderStatusBadge(
                    lang,
                    false,
                    t(lang, "settings.meshstudio.error", { msg: state.error }),
                  )}</div>`
                : ""
            }
          </div>
        </div>
        <p class="settings-group-footer">${escapeHtml(t(lang, "settings.meshstudio.overviewSub"))}</p>
      </section>

      <section class="settings-section">
        <div class="settings-section-header">
          <h2 class="settings-section-title">${escapeHtml(t(lang, "settings.meshstudio.componentsTitle"))}</h2>
        </div>
        <div class="settings-group">
          ${componentRows}
        </div>
        <p class="settings-group-footer">${escapeHtml(t(lang, "settings.meshstudio.componentsSub"))}</p>
      </section>

      <section class="settings-section">
        <div class="settings-section-header">
          <h2 class="settings-section-title">${escapeHtml(t(lang, "settings.meshstudio.blenderTitle"))}</h2>
        </div>
        <div class="settings-group">
          <div class="setting-row">
            <div class="setting-row-copy">
              <div class="setting-label">
                <span>Blender</span>
                ${
                  status
                    ? renderStatusBadge(
                        lang,
                        blenderReady,
                        blenderReady
                          ? t(lang, "settings.meshstudio.blenderDetected")
                          : t(lang, "settings.meshstudio.blenderMissing"),
                      )
                    : ""
                }
              </div>
              <div class="setting-desc">${escapeHtml(t(lang, "settings.meshstudio.blenderDesc"))}</div>
            </div>
          </div>
        </div>
        <p class="settings-group-footer">${escapeHtml(t(lang, "settings.meshstudio.blenderSub"))}</p>
      </section>

      <section class="settings-section">
        <div class="settings-section-header">
          <h2 class="settings-section-title">${escapeHtml(t(lang, "settings.meshstudio.prereqTitle"))}</h2>
        </div>
        <div class="settings-group">
          ${prereqRows}
          ${
            extraMissing
              ? `<div class="setting-row-block meshstudio-extra-tools"><div class="setting-desc">${escapeHtml(
                  t(lang, "settings.meshstudio.prereqOther"),
                )}</div><div class="preset-row">${extraMissing}</div></div>`
              : ""
          }
        </div>
        <p class="settings-group-footer">${escapeHtml(t(lang, "settings.meshstudio.prereqSub"))}</p>
      </section>
      ${renderConfirmModal(lang)}
    `;
  }

  function bind(root: HTMLElement): void {
    root.querySelector<HTMLButtonElement>("#btn-meshstudio-refresh")?.addEventListener("click", () => {
      void loadStatus(true);
    });
    root.querySelector<HTMLButtonElement>("#btn-meshstudio-open")?.addEventListener("click", () => {
      void runOpen();
    });
    root.querySelectorAll<HTMLButtonElement>("[data-meshstudio-install]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const component = btn.dataset.meshstudioInstall as MeshStudioComponent | undefined;
        if (component) requestInstall(component);
      });
    });

    const overlay = root.querySelector<HTMLElement>("#meshstudio-confirm-overlay");
    const dialog = root.querySelector<HTMLElement>("#meshstudio-confirm-dialog");
    const cancelBtn = root.querySelector<HTMLButtonElement>("#meshstudio-confirm-cancel");
    const acceptBtn = root.querySelector<HTMLButtonElement>("#meshstudio-confirm-accept");

    if (overlay && dialog && cancelBtn && acceptBtn) {
      overlay.addEventListener("click", (ev) => {
        if (ev.target === overlay) cancelInstall();
      });
      cancelBtn.addEventListener("click", () => cancelInstall());
      acceptBtn.addEventListener("click", () => void confirmInstall());
      dialog.addEventListener("keydown", (ev) => {
        if (ev.key === "Escape") {
          ev.preventDefault();
          cancelInstall();
          return;
        }
        if (ev.key === "Tab") trapDialogFocus(dialog, ev);
      });
    }

    if (pendingFocus) {
      pendingFocus = false;
      cancelBtn?.focus();
    }

    if (state.confirming === null && restoreFocusTo !== null) {
      const component = restoreFocusTo;
      restoreFocusTo = null;
      root
        .querySelector<HTMLButtonElement>(`[data-meshstudio-install="${component}"]`)
        ?.focus();
    }
  }

  function ensureLoaded(): void {
    if (disposed) return;
    if (!state.attempted && !state.status) void loadStatus();
  }

  function dispose(): void {
    disposed = true;
  }

  return { render, bind, ensureLoaded, dispose };
}
