import { t } from "../i18n";
import { escapeHtml, formatError, getHyprlandSetup, installHyprlandSetup, uninstallHyprlandSetup } from "../ipc";
import type { AppLanguage, AppPreferences, HyprlandSetupStatus } from "../types";

/** Shared by the setup tour and Settings > Shortcuts. */
export interface HyprlandSetupState {
  status: HyprlandSetupStatus | null;
  busy: boolean;
  error: string;
  /** "Remove" was pressed: the tour does not put back what the user took out. */
  removed: boolean;
}

export function newHyprlandSetupState(): HyprlandSetupState {
  return { status: null, busy: false, error: "", removed: false };
}

function keyNames(spec: string): string {
  return spec
    .replace(/Command|Super/gi, "Super")
    .replace(/Option|Alt/gi, "Alt")
    .replace(/Control|Ctrl/gi, "Ctrl");
}

export function hyprlandSetupRowHtml(
  l: AppLanguage,
  setup: HyprlandSetupState,
  prefs: Pick<AppPreferences, "idleShortcut" | "dragTrigger"> | null,
): string {
  const status = setup.status;
  if (!status?.available) return "";
  const vars = {
    idleCombo: keyNames(prefs?.idleShortcut ?? "Alt+Shift+Space"),
    dragKey: keyNames(prefs?.dragTrigger ?? "Down"),
  };
  // The wheel shortcut is left out when FLIP does not provide it.
  const dragOnly = status.ownShortcut || Boolean(status.shortcutTakenBy);
  const notes = [
    status.complete
      ? t(l, dragOnly ? "hypr.descInstalledDragOnly" : "hypr.descInstalled", vars)
      : t(l, dragOnly ? "hypr.descDragOnly" : "hypr.desc", vars),
  ];
  if (status.ownShortcut) notes.push(t(l, "hypr.ownShortcut"));
  if (status.shortcutTakenBy) {
    notes.push(t(l, "hypr.shortcutTaken", { ...vars, owner: status.shortcutTakenBy }));
  }
  if (status.dragKeyUnsupported) notes.push(t(l, "hypr.dragKeyUnsupported", vars));
  if (status.backupPath && !setup.error) notes.push(t(l, "hypr.backup", { path: status.backupPath }));
  const install = `<button type="button" class="btn btn-primary btn-sm" id="hypr-install" ${setup.busy ? "disabled" : ""}>${escapeHtml(t(l, setup.busy ? "hypr.installing" : "hypr.install"))}</button>`;
  const remove = `<button type="button" class="btn btn-sm" id="hypr-remove" ${setup.busy ? "disabled" : ""}>${escapeHtml(t(l, "hypr.remove"))}</button>`;
  const buttons = `${status.complete ? "" : install}${status.installed ? remove : ""}`;
  const state = status.complete ? "hypr.active" : status.installed ? "hypr.incomplete" : "hypr.notSetUp";
  return `
    <div class="setting-row" id="hypr-setup">
      <div class="setting-row-copy">
        <div class="setting-label">
          <span>${escapeHtml(t(l, "hypr.label"))}</span>
          <span class="status-inline ${status.complete ? "is-ok" : "is-warn"}"><span class="status-dot"></span>${escapeHtml(t(l, state))}</span>
        </div>
        ${notes.map((note) => `<div class="setting-desc">${escapeHtml(note)}</div>`).join("")}
        ${setup.error ? `<div class="setting-desc status-inline is-warn" role="alert">${escapeHtml(setup.error)}</div>` : ""}
      </div>
      <div class="onboarding-perm-actions">${buttons}</div>
    </div>`;
}

/** Reads the status again; true when it is not what `setup` was showing. */
export async function reloadHyprlandSetup(setup: HyprlandSetupState): Promise<boolean> {
  const next = await getHyprlandSetup().catch(() => null);
  const shown = setup.status;
  if (!next || setup.busy) return false;
  if (
    shown?.available === next.available &&
    shown.installed === next.installed &&
    shown.complete === next.complete &&
    shown.ownShortcut === next.ownShortcut &&
    shown.shortcutTakenBy === next.shortcutTakenBy &&
    shown.dragKeyUnsupported === next.dragKeyUnsupported
  ) {
    return false;
  }
  setup.status = next;
  setup.error = "";
  return true;
}

async function runSetup(
  setup: HyprlandSetupState,
  action: () => Promise<HyprlandSetupStatus>,
  render: () => void,
): Promise<void> {
  if (setup.busy) return;
  setup.busy = true;
  setup.error = "";
  render();
  try {
    setup.status = await action();
  } catch (err) {
    setup.error = formatError(err);
  } finally {
    setup.busy = false;
  }
  render();
}

/** The setup tour checks that everything is in place and installs what is not. */
export async function ensureHyprlandSetup(
  setup: HyprlandSetupState,
  render: () => void,
): Promise<void> {
  if (await reloadHyprlandSetup(setup)) render();
  const status = setup.status;
  if (!status?.available || status.complete || setup.removed) return;
  await runSetup(setup, installHyprlandSetup, render);
}

/** Wires the row's buttons; `render` redraws the view that holds it. */
export function bindHyprlandSetupRow(
  root: ParentNode,
  setup: HyprlandSetupState,
  render: () => void,
): void {
  root.querySelector("#hypr-install")?.addEventListener("click", () => {
    setup.removed = false;
    void runSetup(setup, installHyprlandSetup, render);
  });
  root.querySelector("#hypr-remove")?.addEventListener("click", () => {
    setup.removed = true;
    void runSetup(setup, uninstallHyprlandSetup, render);
  });
}
