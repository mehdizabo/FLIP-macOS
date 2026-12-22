import { describe, expect, test } from "bun:test";
import { EN_STRINGS, IT_STRINGS, t } from "../i18n";
import {
  buildTutorialWheelSvg,
  clampTutorialTab,
  nextTutorialTab,
  ONBOARDING_TUTORIAL_TABS,
  permissionsSatisfied,
  prevTutorialTab,
  TUTORIAL_TAB_COUNT,
  tutorialPrimaryAction,
  tutorialTabForKey,
  type OnboardingTutorialTab,
} from "./OnboardingView";

describe("OnboardingView interactive tutorial", () => {
  test("exposes 4 cards backed by the ob.tabNTitle / ob.tabNBody i18n keys", () => {
    expect(TUTORIAL_TAB_COUNT).toBe(4);
    expect(ONBOARDING_TUTORIAL_TABS.map((tab) => tab.id)).toEqual([1, 2, 3, 4]);
    for (const tab of ONBOARDING_TUTORIAL_TABS) {
      expect(tab.titleKey).toBe(`ob.tab${tab.id}Title` as OnboardingTutorialTab["titleKey"]);
      expect(tab.bodyKey).toBe(`ob.tab${tab.id}Body` as OnboardingTutorialTab["bodyKey"]);
      for (const key of [tab.titleKey, tab.bodyKey]) {
        expect(EN_STRINGS[key].trim().length).toBeGreaterThan(0);
        expect(IT_STRINGS[key].trim().length).toBeGreaterThan(0);
      }
    }
    expect(t("en", "ob.tab1Title")).toBe("Drag and release");
    expect(t("it", "ob.tab1Title")).toBe("Trascina e rilascia");
  });

  test("tab navigation wraps with arrows and clamps out-of-range indices", () => {
    expect(nextTutorialTab(0)).toBe(1);
    expect(nextTutorialTab(3)).toBe(0);
    expect(prevTutorialTab(0)).toBe(3);
    expect(prevTutorialTab(2)).toBe(1);

    expect(clampTutorialTab(-5)).toBe(0);
    expect(clampTutorialTab(99)).toBe(3);
    expect(clampTutorialTab(2.9)).toBe(2);
    expect(clampTutorialTab(Number.NaN)).toBe(0);
    expect(clampTutorialTab(1.2, 2)).toBe(1);
    expect(clampTutorialTab(5, 0)).toBe(0);
  });

  test("keyboard map: ArrowLeft/ArrowRight wrap, Home/End jump, other keys ignored", () => {
    expect(tutorialTabForKey("ArrowRight", 0)).toBe(1);
    expect(tutorialTabForKey("ArrowRight", 3)).toBe(0);
    expect(tutorialTabForKey("ArrowLeft", 0)).toBe(3);
    expect(tutorialTabForKey("ArrowLeft", 2)).toBe(1);
    expect(tutorialTabForKey("Home", 2)).toBe(0);
    expect(tutorialTabForKey("End", 0)).toBe(3);
    expect(tutorialTabForKey("Enter", 1)).toBeNull();
    expect(tutorialTabForKey("Tab", 1)).toBeNull();
    expect(tutorialTabForKey("a", 1)).toBeNull();
  });

  test("primary action says next until the last card, then permissions or finish", () => {
    const pending = { accessibility: false, automationFinder: "not_determined" } as const;
    const granted = { accessibility: true, automationFinder: "granted" } as const;
    const partial = { accessibility: true, automationFinder: "not_determined" } as const;

    expect(permissionsSatisfied(pending)).toBe(false);
    expect(permissionsSatisfied(partial)).toBe(false);
    expect(permissionsSatisfied(granted)).toBe(true);

    expect(tutorialPrimaryAction(0, pending)).toBe("next");
    expect(tutorialPrimaryAction(1, pending)).toBe("next");
    expect(tutorialPrimaryAction(2, pending)).toBe("next");
    expect(tutorialPrimaryAction(3, pending)).toBe("permissions");
    expect(tutorialPrimaryAction(3, partial)).toBe("permissions");
    expect(tutorialPrimaryAction(3, granted)).toBe("finish");
    expect(tutorialPrimaryAction(3, granted, undefined, true)).toBe("permissions");
    // Clamps out-of-range indices before deciding
    expect(tutorialPrimaryAction(-1, granted)).toBe("next");
    expect(tutorialPrimaryAction(9, granted)).toBe("finish");
  });

  test("mini wheel SVG changes state per card", () => {
    const tab1 = buildTutorialWheelSvg(0);
    expect(tab1).toContain("tutorial-wheel-sector is-lit");
    expect(tab1).toContain("#FF7A18");
    expect(tab1).toContain("tutorial-wheel-cursor");
    // 8 base sectors, exactly one highlighted on card 1
    expect(tab1.match(/class="tutorial-wheel-sector is-lit"/g)?.length).toBe(1);
    expect(tab1.match(/class="tutorial-wheel-sector( is-lit)?"/g)?.length).toBe(8);

    const tab2 = buildTutorialWheelSvg(1);
    expect(tab2).toContain("tutorial-wheel-hold-ring");
    expect(tab2).toContain("tutorial-wheel-hold-track");
    expect(tab2).not.toContain("is-lit");

    const tab3 = buildTutorialWheelSvg(2);
    expect(tab3).toContain("tutorial-wheel-key");
    for (const letter of ["R", "T", "A", "G", "Z"]) {
      expect(tab3).toContain(`>${letter}</text>`);
    }
    expect(tab3).not.toContain("is-lit");

    const tab4 = buildTutorialWheelSvg(3);
    expect(tab4).toContain("tutorial-wheel-hub-ring");
    expect(tab4).not.toContain("tutorial-wheel-key");
    expect(tab4).not.toContain("is-lit");
  });
});
