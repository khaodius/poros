// The part of this window the screen shows. A window can reach past a screen's edge or under its
// taskbar, and a menu kept inside the window alone is cut off there.

import { getCurrentWindow } from "@tauri-apps/api/window";
import type { Bounds } from "./menuPlacement";
import { measureWorkAreas, type WorkArea } from "./windowAreas";

/** Where this window's content starts on screen, in physical pixels, and its scale. */
export interface ContentOrigin {
  left: number;
  top: number;
  scale: number;
}

let origin: ContentOrigin | null = null;
let workAreas: WorkArea[] = [];

/**
 * The part of `viewport` on the screen holding `point` (both in this window's CSS pixels), less
 * that screen's taskbars and docks; all of `viewport` when no screen holds the point.
 */
export function visiblePart(
  viewport: Bounds,
  content: ContentOrigin,
  areas: WorkArea[],
  point: { x: number; y: number },
): Bounds {
  const screen = areas
    .map((area) => ({
      left: (area.left - content.left) / content.scale,
      top: (area.top - content.top) / content.scale,
      right: (area.left + area.width - content.left) / content.scale,
      bottom: (area.top + area.height - content.top) / content.scale,
    }))
    .find(
      (area) =>
        point.x >= area.left &&
        point.x < area.right &&
        point.y >= area.top &&
        point.y < area.bottom,
    );
  if (!screen) return viewport;
  return {
    left: Math.max(viewport.left, screen.left),
    top: Math.max(viewport.top, screen.top),
    right: Math.min(viewport.right, screen.right),
    bottom: Math.min(viewport.bottom, screen.bottom),
  };
}

/** The part of this window a menu opened at `point` can be seen in, in CSS pixels. */
export function visibleBounds(point: { x: number; y: number }): Bounds {
  const viewport = { left: 0, top: 0, right: window.innerWidth, bottom: window.innerHeight };
  return origin ? visiblePart(viewport, origin, workAreas, point) : viewport;
}

async function measure(): Promise<void> {
  const current = getCurrentWindow();
  const [position, scale, areas] = await Promise.all([
    current.innerPosition(),
    current.scaleFactor(),
    measureWorkAreas(),
  ]);
  origin = { left: position.x, top: position.y, scale };
  workAreas = areas;
}

/** Keeps up with where this window is on screen as it moves, resizes or changes screens. */
export function trackVisibleArea(): () => void {
  let measuring = false;
  let stale = false;
  let stopped = false;
  const remeasure = () => {
    if (measuring) {
      stale = true;
      return;
    }
    measuring = true;
    measure()
      .catch(() => {
        origin = null;
        workAreas = [];
      })
      .finally(() => {
        measuring = false;
        if (!stale || stopped) return;
        stale = false;
        remeasure();
      });
  };

  let subscriptions: Promise<() => void>[];
  try {
    const current = getCurrentWindow();
    subscriptions = [
      current.onMoved(remeasure),
      current.onResized(remeasure),
      current.onScaleChanged(remeasure),
    ].map((subscription) => subscription.catch(() => () => undefined));
  } catch {
    return () => undefined;
  }
  // Screens and taskbars can change while the window is in the background.
  window.addEventListener("focus", remeasure);
  remeasure();
  return () => {
    stopped = true;
    window.removeEventListener("focus", remeasure);
    for (const subscription of subscriptions) void subscription.then((unlisten) => unlisten());
  };
}
