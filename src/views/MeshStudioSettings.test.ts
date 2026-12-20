import { beforeEach, describe, expect, test } from "bun:test";
import { EN_STRINGS, IT_STRINGS, t } from "../i18n";
import * as mesh from "./MeshStudioSettings";

type MeshStudioComponent = "tripo" | "curio" | "multiview" | "upscale" | "trellis";
type MeshStudioStatus = {
  tripo: boolean;
  curio: boolean;
  multiview: boolean;
  upscale: boolean;
  trellis: boolean;
  blender: boolean;
  missingTools: string[];
  installing: MeshStudioComponent | null;
};

const baseStatus: MeshStudioStatus = {
  tripo: false,
  curio: false,
  multiview: false,
  upscale: false,
  trellis: false,
  blender: false,
  missingTools: [],
  installing: null,
};

const ipcCalls = {
  status: 0,
  installs: [] as MeshStudioComponent[],
  opens: 0,
};
let currentStatus: MeshStudioStatus = { ...baseStatus };
let installFails = false;

function makeApi(): mesh.MeshStudioApi {
  return {
    getMeshStudioStatus: async () => {
      ipcCalls.status += 1;
      return currentStatus;
    },
    installMeshStudioComponent: async (component) => {
      ipcCalls.installs.push(component);
      if (installFails) throw new Error("boom");
      currentStatus = { ...currentStatus, [component]: true, installing: null };
      return currentStatus;
    },
    openMeshStudio: async () => {
      ipcCalls.opens += 1;
    },
  };
}

type FakeEvent = {
  key?: string;
  shiftKey?: boolean;
  target?: unknown;
  preventDefault?: () => void;
};

type FakeElement = {
  dataset: Record<string, string>;
  listeners: Record<string, (ev?: FakeEvent) => void>;
  focusCount: number;
  addEventListener: (type: string, fn: (ev?: FakeEvent) => void) => void;
  click: (ev?: FakeEvent) => void;
  keydown: (ev?: FakeEvent) => void;
  focus: () => void;
  querySelectorAll: (selector: string) => FakeElement[];
};

function fakeElement(id: string): FakeElement {
  const el: FakeElement = {
    dataset: {},
    listeners: {},
    focusCount: 0,
    addEventListener(type, fn) {
      el.listeners[type] = fn;
    },
    click(ev) {
      el.listeners.click?.(ev);
    },
    keydown(ev) {
      el.listeners.keydown?.(ev);
    },
    focus() {
      el.focusCount += 1;
    },
    querySelectorAll() {
      return [];
    },
  };
  el.dataset.id = id;
  return el;
}

const SINGLE_IDS = [
  "btn-meshstudio-refresh",
  "btn-meshstudio-open",
  "meshstudio-confirm-overlay",
  "meshstudio-confirm-dialog",
  "meshstudio-confirm-cancel",
  "meshstudio-confirm-accept",
];

function fakeRoot(html: string) {
  const singles = new Map<string, FakeElement>();
  for (const id of SINGLE_IDS) {
    if (html.includes(`id="${id}"`)) singles.set(`#${id}`, fakeElement(id));
  }
  const installs = new Map<string, FakeElement>();
  for (const match of html.matchAll(/data-meshstudio-install="([a-z]+)"/g)) {
    const el = fakeElement(`install-${match[1]}`);
    el.dataset.meshstudioInstall = match[1];
    installs.set(match[1], el);
  }
  const dialog = singles.get("#meshstudio-confirm-dialog");
  if (dialog) {
    dialog.querySelectorAll = (selector: string) => {
      if (selector !== "button:not([disabled])") return [];
      return ["#meshstudio-confirm-cancel", "#meshstudio-confirm-accept"]
        .map((key) => singles.get(key))
        .filter((el): el is FakeElement => Boolean(el));
    };
  }
  const root = {
    querySelector: (selector: string) => singles.get(selector) ?? null,
    querySelectorAll: (selector: string) =>
      selector === "[data-meshstudio-install]" ? Array.from(installs.values()) : [],
  } as unknown as HTMLElement;
  return { root, singles, installs };
}

async function flush(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i++) {
    await Promise.resolve();
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
  }
}

beforeEach(() => {
  ipcCalls.status = 0;
  ipcCalls.installs = [];
  ipcCalls.opens = 0;
  currentStatus = { ...baseStatus };
  installFails = false;
});

describe("Mesh Studio i18n", () => {
  test("every component has label, description and detail text in EN and IT", () => {
    for (const component of mesh.MESH_STUDIO_COMPONENTS) {
      for (const key of [
        mesh.meshStudioComponentLabelKey(component),
        mesh.meshStudioComponentDescKey(component),
        mesh.meshStudioComponentDetailKey(component),
      ]) {
        expect(EN_STRINGS[key].trim().length).toBeGreaterThan(0);
        expect(IT_STRINGS[key].trim().length).toBeGreaterThan(0);
      }
    }
  });

  test("section keys render in both languages with matching placeholders", () => {
    expect(t("en", "nav.meshStudio")).toBe("Mesh Studio");
    expect(t("it", "nav.meshStudio")).toBe("Mesh Studio");
    expect(t("en", "settings.title.meshstudio")).toBe("Mesh Studio");
    expect(t("it", "settings.title.meshstudio")).toBe("Mesh Studio");
    expect(t("en", "settings.meshstudio.readyCount", { ready: 1, total: 4 })).toBe(
      "1 of 4 components ready",
    );
    expect(t("it", "settings.meshstudio.readyCount", { ready: 1, total: 4 })).toBe(
      "1 componenti su 4 pronti",
    );
    expect(t("en", "settings.meshstudio.installConfirmTitle", { name: "Retopology" })).toBe(
      "Install Retopology?",
    );
    expect(t("it", "settings.meshstudio.installConfirmTitle", { name: "Retopologia" })).toBe(
      "Installare Retopologia?",
    );
  });
});

describe("Mesh Studio status helpers", () => {
  test("component order is stable and readiness maps to each boolean", () => {
    expect(mesh.MESH_STUDIO_COMPONENTS).toEqual([
      "tripo",
      "curio",
      "multiview",
      "upscale",
      "trellis",
    ]);
    const status: MeshStudioStatus = { ...baseStatus, tripo: true, upscale: true };
    expect(mesh.meshStudioComponentReady(status, "tripo")).toBe(true);
    expect(mesh.meshStudioComponentReady(status, "curio")).toBe(false);
    expect(mesh.meshStudioReadyCount(status)).toBe(2);
    expect(mesh.meshStudioReadyCount(null)).toBe(0);
  });

  test("install is offered only when the component is missing and nothing else is busy", () => {
    const status: MeshStudioStatus = { ...baseStatus, tripo: true };
    expect(mesh.meshStudioCanInstall(null, "curio", null)).toBe(false);
    expect(mesh.meshStudioCanInstall(status, "tripo", null)).toBe(false);
    expect(mesh.meshStudioCanInstall(status, "curio", null)).toBe(true);
    expect(mesh.meshStudioCanInstall(status, "curio", "multiview")).toBe(false);
    expect(
      mesh.meshStudioCanInstall({ ...status, installing: "multiview" }, "curio", null),
    ).toBe(false);
    expect(
      mesh.meshStudioCanInstall({ ...status, installing: "curio" }, "curio", null),
    ).toBe(false);
  });

  test("busy component prefers the in-flight request, then the backend state", () => {
    expect(mesh.meshStudioBusyComponent(baseStatus, null)).toBeNull();
    expect(mesh.meshStudioBusyComponent({ ...baseStatus, installing: "upscale" }, null)).toBe(
      "upscale",
    );
    expect(
      mesh.meshStudioBusyComponent({ ...baseStatus, installing: "upscale" }, "tripo"),
    ).toBe("tripo");
  });

  test("prerequisites: uv, Swift and Cargo are matched from missingTools", () => {
    expect(mesh.meshStudioPrerequisitePresent(null, "uv")).toBe(false);
    const allPresent: MeshStudioStatus = { ...baseStatus, missingTools: [] };
    expect(mesh.meshStudioPrerequisitePresent(allPresent, "uv")).toBe(true);
    expect(mesh.meshStudioPrerequisitePresent(allPresent, "swift")).toBe(true);
    expect(mesh.meshStudioPrerequisitePresent(allPresent, "cargo")).toBe(true);

    const missingUv: MeshStudioStatus = { ...baseStatus, missingTools: ["uv"] };
    expect(mesh.meshStudioPrerequisitePresent(missingUv, "uv")).toBe(false);
    expect(mesh.meshStudioPrerequisitePresent(missingUv, "swift")).toBe(true);
    expect(mesh.meshStudioPrerequisitePresent(missingUv, "cargo")).toBe(true);

    const missingBuild: MeshStudioStatus = { ...baseStatus, missingTools: ["Swift", "Cargo"] };
    expect(mesh.meshStudioPrerequisitePresent(missingBuild, "swift")).toBe(false);
    expect(mesh.meshStudioPrerequisitePresent(missingBuild, "cargo")).toBe(false);
    expect(mesh.meshStudioPrerequisitePresent(missingBuild, "uv")).toBe(true);

    expect(mesh.meshStudioExtraMissingTools(missingBuild)).toEqual([]);
    expect(
      mesh.meshStudioExtraMissingTools({ ...baseStatus, missingTools: ["uv", "python3", "blender"] }),
    ).toEqual(["python3"]);
    expect(
      mesh.meshStudioExtraMissingTools({
        ...baseStatus,
        missingTools: ["tripo", "curio", "multiview", "upscale", "trellis", "blender", "git"],
      }),
    ).toEqual(["git"]);
  });
});

describe("Mesh Studio settings controller", () => {
  function openConfirm(
    controller: mesh.MeshStudioSettingsController,
    component: MeshStudioComponent,
  ) {
    const rows = fakeRoot(controller.render("en"));
    controller.bind(rows.root);
    rows.installs.get(component)!.click();
    const modal = fakeRoot(controller.render("en"));
    controller.bind(modal.root);
    return modal;
  }

  test("loads the status once per mount, re-renders, and refreshes on demand", async () => {
    let renders = 0;
    const controller = mesh.createMeshStudioSettings(() => {
      renders += 1;
    }, makeApi());
    controller.ensureLoaded();
    controller.ensureLoaded();
    await flush();
    expect(ipcCalls.status).toBe(1);
    expect(renders).toBe(2);

    controller.ensureLoaded();
    await flush();
    expect(ipcCalls.status).toBe(1);

    const html = controller.render("en");
    expect(html).toContain("0 of 5 components ready");
    expect(html).toContain("Image to model");
    expect(html).toContain("Retopology");
    expect(html).toContain("Multi-photo reconstruction");
    expect(html).toContain("Texture upscale");
    expect(html).toContain("TRELLIS image to 3D");
    expect(html).toContain("Blender");
    expect(html).toContain("uv (Python environments)");

    const { root, singles } = fakeRoot(html);
    controller.bind(root);
    singles.get("#btn-meshstudio-refresh")!.click();
    await flush();
    expect(ipcCalls.status).toBe(2);

    controller.dispose();
  });

  test("requesting an install opens an accessible modal without installing; confirming installs once", async () => {
    const controller = mesh.createMeshStudioSettings(() => {}, makeApi());
    controller.ensureLoaded();
    await flush();

    const modal = openConfirm(controller, "tripo");
    expect(ipcCalls.installs).toEqual([]);

    const html = controller.render("en");
    expect(html).toContain('role="dialog"');
    expect(html).toContain('aria-modal="true"');
    expect(html).toContain('aria-labelledby="meshstudio-confirm-title"');
    expect(html).toContain('aria-describedby="meshstudio-confirm-detail"');
    expect(html).toContain("Install Image to model?");
    expect(html).toContain("1.7 GB");
    expect(html).toContain('data-meshstudio-install="tripo" disabled');
    // The safe action receives focus when the dialog opens.
    expect(modal.singles.get("#meshstudio-confirm-cancel")!.focusCount).toBe(1);

    const accept = modal.singles.get("#meshstudio-confirm-accept")!;
    accept.click();
    accept.click();
    expect(controller.render("en")).toContain("Installing Image to model…");
    expect(controller.render("en")).toContain("disabled");

    await flush();
    expect(ipcCalls.installs).toEqual(["tripo"]);
    expect(controller.render("en")).toContain("Image to model installed.");
    expect(controller.render("en")).toContain("1 of 5 components ready");
    expect(controller.render("en")).not.toContain('role="dialog"');
    controller.dispose();
  });

  test("cancel, backdrop click and Escape close the modal without installing", async () => {
    const controller = mesh.createMeshStudioSettings(() => {}, makeApi());
    controller.ensureLoaded();
    await flush();

    let modal = openConfirm(controller, "curio");
    modal.singles.get("#meshstudio-confirm-cancel")!.click();
    await flush();
    expect(ipcCalls.installs).toEqual([]);
    expect(controller.render("en")).not.toContain('role="dialog"');

    modal = openConfirm(controller, "curio");
    const overlay = modal.singles.get("#meshstudio-confirm-overlay")!;
    overlay.click({ target: overlay });
    await flush();
    expect(ipcCalls.installs).toEqual([]);
    expect(controller.render("en")).not.toContain('role="dialog"');

    modal = openConfirm(controller, "curio");
    let prevented = false;
    modal.singles.get("#meshstudio-confirm-dialog")!.keydown({
      key: "Escape",
      preventDefault: () => {
        prevented = true;
      },
    });
    expect(prevented).toBe(true);
    await flush();
    expect(ipcCalls.installs).toEqual([]);
    expect(controller.render("en")).not.toContain('role="dialog"');
    expect(controller.render("en")).toContain('data-meshstudio-install="curio"');
    controller.dispose();
  });

  test("Tab keeps focus inside the dialog", async () => {
    const controller = mesh.createMeshStudioSettings(() => {}, makeApi());
    controller.ensureLoaded();
    await flush();

    const modal = openConfirm(controller, "tripo");
    const dialog = modal.singles.get("#meshstudio-confirm-dialog")!;
    const cancel = modal.singles.get("#meshstudio-confirm-cancel")!;
    const accept = modal.singles.get("#meshstudio-confirm-accept")!;

    const globalDoc = globalThis as { document?: unknown };
    const previous = globalDoc.document;
    globalDoc.document = { activeElement: cancel };
    try {
      let prevented = false;
      dialog.keydown({
        key: "Tab",
        preventDefault: () => {
          prevented = true;
        },
      });
      expect(prevented).toBe(true);
      expect(accept.focusCount).toBe(1);
    } finally {
      if (previous === undefined) delete globalDoc.document;
      else globalDoc.document = previous;
    }
    controller.dispose();
  });

  test("failures render an error and the install can be retried", async () => {
    const controller = mesh.createMeshStudioSettings(() => {}, makeApi());
    controller.ensureLoaded();
    await flush();

    installFails = true;
    let modal = openConfirm(controller, "curio");
    modal.singles.get("#meshstudio-confirm-accept")!.click();
    await flush();
    expect(ipcCalls.installs).toEqual(["curio"]);
    const errorHtml = controller.render("en");
    expect(errorHtml).toContain("Mesh Studio error: boom");
    expect(errorHtml).toContain('data-meshstudio-install="curio"');
    expect(errorHtml).not.toContain('role="dialog"');

    installFails = false;
    modal = openConfirm(controller, "curio");
    modal.singles.get("#meshstudio-confirm-accept")!.click();
    await flush();
    expect(ipcCalls.installs).toEqual(["curio", "curio"]);
    expect(controller.render("en")).toContain("Retopology installed.");
    controller.dispose();
  });

  test("open Mesh Studio is guarded against duplicate requests", async () => {
    const controller = mesh.createMeshStudioSettings(() => {}, makeApi());
    controller.ensureLoaded();
    await flush();

    const { root, singles } = fakeRoot(controller.render("en"));
    controller.bind(root);
    singles.get("#btn-meshstudio-open")!.click();
    singles.get("#btn-meshstudio-open")!.click();
    await flush();
    expect(ipcCalls.opens).toBe(1);
    controller.dispose();
  });
});
