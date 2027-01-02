import { describe, expect, it } from "vitest";
import { insetBounds, placeMenuAt, placeSubmenu } from "./menuPlacement";

const screen = { left: 0, top: 0, right: 1000, bottom: 800 };
const menu = { width: 300, height: 400 };

describe("placeMenuAt", () => {
  it("opens below and right of the point when there is room", () => {
    expect(placeMenuAt({ x: 100, y: 100 }, menu, screen)).toEqual({ left: 100, top: 100 });
  });

  it("opens above the point when there is no room below", () => {
    expect(placeMenuAt({ x: 100, y: 600 }, menu, screen)).toEqual({ left: 100, top: 200 });
  });

  it("opens left of the point when there is no room on the right", () => {
    expect(placeMenuAt({ x: 900, y: 100 }, menu, screen)).toEqual({ left: 600, top: 100 });
  });

  it("moves up only as far as it must when it fits neither below nor above", () => {
    expect(placeMenuAt({ x: 100, y: 300 }, { width: 300, height: 700 }, screen)).toEqual({
      left: 100,
      top: 100,
    });
  });

  it("scrolls a menu taller than the room it has, from the top of that room", () => {
    expect(placeMenuAt({ x: 100, y: 300 }, { width: 300, height: 900 }, screen)).toEqual({
      left: 100,
      top: 0,
      maxHeight: 800,
    });
  });

  it("keeps to bounds that end before the window does, such as above a taskbar", () => {
    const aboveTaskbar = { left: 0, top: 0, right: 1000, bottom: 560 };
    const placement = placeMenuAt({ x: 100, y: 500 }, menu, aboveTaskbar);
    expect(placement).toEqual({ left: 100, top: 100 });
    expect(placement.top + menu.height).toBeLessThanOrEqual(aboveTaskbar.bottom);
  });

  it("keeps the start of a menu wider than the room it has in sight", () => {
    expect(placeMenuAt({ x: 100, y: 100 }, { width: 1200, height: 400 }, screen).left).toBe(0);
  });
});

describe("placeSubmenu", () => {
  const item = { left: 400, top: 300, right: 700, bottom: 328 };

  it("opens on the right of its item, lined up with it", () => {
    expect(placeSubmenu(item, { width: 200, height: 100 }, screen)).toEqual({
      left: 704,
      top: 296,
    });
  });

  it("opens on the left of its item when there is no room on the right", () => {
    expect(placeSubmenu(item, menu, screen)).toEqual({ left: 96, top: 296 });
  });

  it("moves up to fit instead of opening above its item", () => {
    expect(placeSubmenu(item, { width: 200, height: 600 }, screen).top).toBe(200);
  });

  it("scrolls when it is taller than the room it has", () => {
    expect(placeSubmenu(item, { width: 200, height: 900 }, screen)).toEqual({
      left: 704,
      top: 0,
      maxHeight: 800,
    });
  });
});

describe("insetBounds", () => {
  it("keeps a margin on every side", () => {
    expect(insetBounds(screen, 4)).toEqual({ left: 4, top: 4, right: 996, bottom: 796 });
  });
});
