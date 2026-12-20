/**
 * Mesh Studio: the typed frontend surface for the `mesh_studio_*` Tauri commands.
 *
 * This module only forwards three fixed command names to the Rust host; it never shells
 * out on its own. Components are whitelisted so no caller can smuggle an arbitrary
 * command or extra argument through the install path.
 */
import { invoke } from "@tauri-apps/api/core";
import { isTauriRuntime } from "./ipc";

/** The installable Mesh Studio components, in the order the UI presents them. */
export const MESH_STUDIO_COMPONENTS = ["tripo", "curio", "multiview", "upscale", "trellis"] as const;

export type MeshStudioComponent = (typeof MESH_STUDIO_COMPONENTS)[number];

export interface MeshStudioStatus {
  tripo: boolean;
  curio: boolean;
  multiview: boolean;
  upscale: boolean;
  trellis: boolean;
  blender: boolean;
  missingTools: string[];
  installing: MeshStudioComponent | null;
}

const COMPONENT_SET: ReadonlySet<string> = new Set(MESH_STUDIO_COMPONENTS);

export function isMeshStudioComponent(value: string): value is MeshStudioComponent {
  return COMPONENT_SET.has(value);
}

/**
 * Browser-preview status. Nothing is installed in the preview, so the mock is all-false
 * and `installMeshStudioComponent` never reports a fabricated installation success.
 */
export function mockMeshStudioStatus(): MeshStudioStatus {
  return {
    tripo: false,
    curio: false,
    multiview: false,
    upscale: false,
    trellis: false,
    blender: false,
    missingTools: [...MESH_STUDIO_COMPONENTS, "blender"],
    installing: null,
  };
}

function deriveMissingTools(status: MeshStudioStatus): string[] {
  const missing: string[] = MESH_STUDIO_COMPONENTS.filter((component) => !status[component]);
  if (!status.blender) missing.push("blender");
  return missing;
}

function coerceStatus(raw: unknown): MeshStudioStatus {
  const fallback = mockMeshStudioStatus();
  if (!raw || typeof raw !== "object") return fallback;
  const r = raw as Record<string, unknown>;

  const flag = (key: string, fb: boolean): boolean => {
    const value = r[key];
    if (typeof value === "boolean") return value;
    if (typeof value === "string") return value.trim().toLowerCase() === "true";
    return fb;
  };

  const status: MeshStudioStatus = {
    tripo: flag("tripo", fallback.tripo),
    curio: flag("curio", fallback.curio),
    multiview: flag("multiview", fallback.multiview),
    upscale: flag("upscale", fallback.upscale),
    trellis: flag("trellis", fallback.trellis),
    blender: flag("blender", fallback.blender),
    missingTools: [],
    installing: null,
  };

  const rawMissing = r.missingTools ?? r.missing_tools;
  status.missingTools = Array.isArray(rawMissing)
    ? rawMissing
        .filter((value): value is string => typeof value === "string")
        .map((value) => value.trim())
        .filter((value) => value !== "")
    : deriveMissingTools(status);

  const rawInstalling = r.installing;
  status.installing =
    typeof rawInstalling === "string" && isMeshStudioComponent(rawInstalling)
      ? rawInstalling
      : null;

  return status;
}

/** Reads the current Mesh Studio component/tool availability. */
export async function getMeshStudioStatus(): Promise<MeshStudioStatus> {
  if (!isTauriRuntime()) {
    return mockMeshStudioStatus();
  }
  return coerceStatus(await invoke<unknown>("mesh_studio_status"));
}

/**
 * Installs one whitelisted component and resolves with the refreshed status. Any other
 * component id is rejected before it can reach the host.
 */
export async function installMeshStudioComponent(
  component: MeshStudioComponent,
): Promise<MeshStudioStatus> {
  if (!isMeshStudioComponent(component)) {
    throw new Error(`Unknown Mesh Studio component: ${String(component)}`);
  }
  if (!isTauriRuntime()) {
    // Browser preview: nothing is installed, so report the unchanged status, never success.
    return mockMeshStudioStatus();
  }
  return coerceStatus(
    await invoke<unknown>("install_mesh_studio_component", { component }),
  );
}

/**
 * Opens the Mesh Studio window. When `images` is given, the selected files
 * (absolute paths the host validates again) are handed to Mesh Studio as
 * separate argv entries; the host never builds a shell string from them.
 */
export async function openMeshStudio(images?: readonly string[]): Promise<void> {
  if (!isTauriRuntime()) return;
  if (images && images.length > 0) {
    await invoke<void>("open_mesh_studio", { images: [...images] });
    return;
  }
  await invoke<void>("open_mesh_studio");
}
