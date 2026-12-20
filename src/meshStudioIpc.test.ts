import { describe, expect, test } from "bun:test";
import {
  getMeshStudioStatus,
  installMeshStudioComponent,
  isMeshStudioComponent,
  MESH_STUDIO_COMPONENTS,
  mockMeshStudioStatus,
  openMeshStudio,
  type MeshStudioComponent,
} from "./meshStudioIpc";

interface InvokeCall {
  cmd: string;
  args?: Record<string, unknown>;
}

interface Harness {
  calls: InvokeCall[];
  restore: () => void;
}

/**
 * Mirrors src/ipc.test.ts: @tauri-apps/api's isTauri() reads globalThis.isTauri and
 * invoke() goes through window.__TAURI_INTERNALS__.invoke.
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

const fullStatus = {
  tripo: true,
  curio: false,
  multiview: true,
  upscale: false,
  trellis: true,
  blender: true,
  missingTools: ["curio", "upscale"],
  installing: "curio" as MeshStudioComponent | null,
};

describe("Mesh Studio IPC in the browser-preview mock mode", () => {
  test("reports every component missing and never claims an install succeeded", async () => {
    const h = useRuntime(false);
    try {
      const status = await getMeshStudioStatus();
      expect(status).toEqual(mockMeshStudioStatus());
      expect(status.missingTools).toEqual([...MESH_STUDIO_COMPONENTS, "blender"]);
      expect(status.installing).toBeNull();

      const afterInstall = await installMeshStudioComponent("tripo");
      expect(afterInstall.tripo).toBe(false);
      expect(afterInstall.installing).toBeNull();
      expect(afterInstall.missingTools).toContain("tripo");

      await openMeshStudio();
      expect(h.calls).toEqual([]);
    } finally {
      h.restore();
    }
  });
});

describe("Mesh Studio IPC in the Tauri runtime", () => {
  test("getMeshStudioStatus forwards the fixed command and normalizes a camelCase payload", async () => {
    const h = useRuntime(true, () => fullStatus);
    try {
      const status = await getMeshStudioStatus();
      expect(h.calls).toEqual([{ cmd: "mesh_studio_status", args: {} }]);
      expect(status).toEqual(fullStatus);
    } finally {
      h.restore();
    }
  });

  test("normalizes snake_case payloads, fills missing fields and rejects an unknown installing id", async () => {
    const h = useRuntime(true, () => ({
      tripo: true,
      blender: false,
      missing_tools: ["curio", "  ", 7],
      installing: "not-a-component",
    }));
    try {
      const status = await getMeshStudioStatus();
      expect(status.tripo).toBe(true);
      expect(status.curio).toBe(false);
      expect(status.multiview).toBe(false);
      expect(status.upscale).toBe(false);
      expect(status.trellis).toBe(false);
      expect(status.blender).toBe(false);
      expect(status.missingTools).toEqual(["curio"]);
      expect(status.installing).toBeNull();
    } finally {
      h.restore();
    }
  });

  test("derives missingTools when the host sends none", async () => {
    const h = useRuntime(true, () => ({ tripo: true, blender: true }));
    try {
      const status = await getMeshStudioStatus();
      expect(status.missingTools).toEqual(["curio", "multiview", "upscale", "trellis"]);
    } finally {
      h.restore();
    }
  });

  test("installMeshStudioComponent forwards only the whitelisted component", async () => {
    const h = useRuntime(true, () => ({ ...fullStatus, curio: true, installing: null }));
    try {
      const status = await installMeshStudioComponent("curio");
      expect(h.calls).toEqual([
        { cmd: "install_mesh_studio_component", args: { component: "curio" } },
      ]);
      expect(status.curio).toBe(true);
      expect(status.installing).toBeNull();
    } finally {
      h.restore();
    }
  });

  test("installMeshStudioComponent rejects an unknown component before invoking the host", async () => {
    const h = useRuntime(true);
    try {
      let caught: unknown = null;
      try {
        await installMeshStudioComponent("shell" as unknown as MeshStudioComponent);
      } catch (err) {
        caught = err;
      }
      expect(caught instanceof Error).toBe(true);
      expect(caught instanceof Error ? caught.message : "").toBe(
        "Unknown Mesh Studio component: shell",
      );
      expect(h.calls).toEqual([]);
    } finally {
      h.restore();
    }
  });

  test("openMeshStudio invokes the fixed command", async () => {
    const h = useRuntime(true);
    try {
      await openMeshStudio();
      expect(h.calls).toEqual([{ cmd: "open_mesh_studio", args: {} }]);
    } finally {
      h.restore();
    }
  });

  test("openMeshStudio forwards selected images as one array argument", async () => {
    const h = useRuntime(true);
    try {
      const images = ["/tmp/photo one.png", "/tmp/photo-two.jpg"];
      await openMeshStudio(images);
      expect(h.calls).toEqual([{ cmd: "open_mesh_studio", args: { images } }]);
      // The caller's array is copied, never shared with the IPC layer.
      expect(h.calls[0].args?.images).not.toBe(images);

      await openMeshStudio([]);
      expect(h.calls[1]).toEqual({ cmd: "open_mesh_studio", args: {} });
    } finally {
      h.restore();
    }
  });
});

describe("Mesh Studio component guard", () => {
  test("accepts every declared component and nothing else", () => {
    for (const component of MESH_STUDIO_COMPONENTS) {
      expect(isMeshStudioComponent(component)).toBe(true);
    }
    expect(isMeshStudioComponent("blender")).toBe(false);
    expect(isMeshStudioComponent("")).toBe(false);
    expect(isMeshStudioComponent("rm -rf /")).toBe(false);
  });
});
