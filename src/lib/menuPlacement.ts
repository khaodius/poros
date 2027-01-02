// Where a context menu goes so that all of it can be seen.

/** A rectangle in this window's CSS pixels. */
export interface Bounds {
  left: number;
  top: number;
  right: number;
  bottom: number;
}

export interface Size {
  width: number;
  height: number;
}

export interface MenuPlacement {
  left: number;
  top: number;
  /** Set when the menu is taller than the room it has, so it scrolls. */
  maxHeight?: number;
}

export function insetBounds(bounds: Bounds, margin: number): Bounds {
  return {
    left: bounds.left + margin,
    top: bounds.top + margin,
    right: bounds.right - margin,
    bottom: bounds.bottom - margin,
  };
}

/** Keeps a run of `length` starting at `start` inside `min` to `max`, its start first. */
function keepInside(start: number, length: number, min: number, max: number): number {
  return Math.max(min, Math.min(start, max - length));
}

/**
 * Places one side of a menu: after `after` when it fits there, else ending at `before` when it
 * fits there, as the system menus do at the screen's edges, and inside `min` to `max` either way.
 */
function placeAlong(
  length: number,
  after: number,
  before: number,
  min: number,
  max: number,
): number {
  const fitsAfter = after + length <= max;
  const fitsBefore = before - length >= min;
  return keepInside(!fitsAfter && fitsBefore ? before - length : after, length, min, max);
}

function fitHeight(height: number, bounds: Bounds): { height: number; maxHeight?: number } {
  const room = Math.max(0, bounds.bottom - bounds.top);
  return height > room ? { height: room, maxHeight: room } : { height };
}

/**
 * A menu opened at a point: below and right of it, or above and left of it where there is no room,
 * and scrolling when it is taller than `bounds`.
 */
export function placeMenuAt(point: { x: number; y: number }, size: Size, bounds: Bounds) {
  const { height, maxHeight } = fitHeight(size.height, bounds);
  const placement: MenuPlacement = {
    left: placeAlong(size.width, point.x, point.x, bounds.left, bounds.right),
    top: placeAlong(height, point.y, point.y, bounds.top, bounds.bottom),
  };
  if (maxHeight !== undefined) placement.maxHeight = maxHeight;
  return placement;
}

/** The gap between a submenu and the item that opens it. */
export const SUBMENU_GAP = 4;
/** How far a submenu starts above its item, so their first lines line up. */
export const SUBMENU_LIFT = 4;

/**
 * A submenu beside the item that opens it: on the right, or on the left where there is no room,
 * level with the item and moved up only as far as it must be to fit.
 */
export function placeSubmenu(item: Bounds, size: Size, bounds: Bounds) {
  const { height, maxHeight } = fitHeight(size.height, bounds);
  const placement: MenuPlacement = {
    left: placeAlong(
      size.width,
      item.right + SUBMENU_GAP,
      item.left - SUBMENU_GAP,
      bounds.left,
      bounds.right,
    ),
    top: keepInside(item.top - SUBMENU_LIFT, height, bounds.top, bounds.bottom),
  };
  if (maxHeight !== undefined) placement.maxHeight = maxHeight;
  return placement;
}
