import { describe, expect, it } from "vitest";
import { visiblePart } from "./visibleArea";

const viewport = { left: 0, top: 0, right: 1440, bottom: 900 };
const monitor = { left: 0, top: 0, width: 1920, height: 1032, scale: 1 };

describe("visiblePart", () => {
  it("is the whole window when the window is inside the screen", () => {
    const content = { left: 100, top: 80, scale: 1 };
    expect(visiblePart(viewport, content, [monitor], { x: 500, y: 500 })).toEqual(viewport);
  });

  it("ends where the taskbar starts when the window reaches under it", () => {
    const content = { left: 0, top: 300, scale: 1 };
    expect(visiblePart(viewport, content, [monitor], { x: 500, y: 500 })).toEqual({
      left: 0,
      top: 0,
      right: 1440,
      bottom: 732,
    });
  });

  it("ends at the screen's edge when the window reaches past it", () => {
    const content = { left: 800, top: 0, scale: 1 };
    expect(visiblePart(viewport, content, [monitor], { x: 100, y: 100 }).right).toBe(1120);
  });

  it("works in the window's own pixels on a scaled screen", () => {
    const scaled = { left: 0, top: 0, width: 2560, height: 1392, scale: 1.5 };
    const content = { left: 0, top: 240, scale: 1.5 };
    expect(visiblePart(viewport, content, [scaled], { x: 100, y: 100 }).bottom).toBe(768);
  });

  it("takes the screen under the point when the window spans two", () => {
    const right = { left: 1920, top: 0, width: 1920, height: 600, scale: 1 };
    const content = { left: 1200, top: 0, scale: 1 };
    expect(visiblePart(viewport, content, [monitor, right], { x: 900, y: 100 })).toEqual({
      left: 720,
      top: 0,
      right: 1440,
      bottom: 600,
    });
    expect(visiblePart(viewport, content, [monitor, right], { x: 100, y: 100 })).toEqual({
      left: 0,
      top: 0,
      right: 720,
      bottom: 900,
    });
  });

  it("is the whole window when no screen holds the point", () => {
    const content = { left: 0, top: 0, scale: 1 };
    expect(visiblePart(viewport, content, [], { x: 100, y: 100 })).toEqual(viewport);
  });
});
