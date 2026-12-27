// Hands this window's flights to a see-through window above every other while a pane is dragged
// out past this window's edge, where this window cannot draw: the files fly on to the pane out
// on the desktop and land in it. A flight handed over stays there until it lands, and this
// window leaves it out once that window has drawn it. Each frame this window measures how far
// the flights' ends have moved and passes that on. `components/FlightOverlay.tsx` is the page
// of that window.

import { emitTo } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  STILL,
  type FlightDrawing,
  type FlightShifts,
  type OverlayDrawing,
} from "../lib/fileFlight";
import {
  FLIGHT_OVERLAY_FOLLOW_EVENT,
  FLIGHT_OVERLAY_WINDOW,
  flightOverlay,
  onFlightOverlayShown,
} from "../lib/ipc";
import { systemIconLookup } from "../lib/systemIcons";
import { isSettled } from "../lib/transfers";
import { onScreen, screensCovering, thisWindowArea, type ScreenRect } from "../lib/windowAreas";
import { useDragStore } from "./dragStore";
import { useFlightStore, type Flight } from "./fileFlight";
import { useSettingsStore } from "./settingsStore";
import { useSystemIconStore } from "./systemIconStore";
import { useTransferStore } from "./transferStore";

/** The flights handed over, which stay there until they land. */
const handed = new Set<number>();
/** How far each flight's ends have moved, as last measured. */
const latest = new Map<number, FlightShifts>();
/** Moves measured this frame of flights handed over, sent together once the frame is drawn. */
let unsent = new Map<number, FlightShifts>();
let sendTimer: number | null = null;
let generation = 0;
/** The flights each drawing handed over held, until the overlay says it shows them. */
const drawn = new Map<number, number[]>();
/** The part of the screen the overlay covers, which only grows while flights are handed over. */
let region: ScreenRect | null = null;
let available = false;

/**
 * The window has left a dragged pane to the drag preview on the desktop, or the pane is on its
 * way to another window or out onto the desktop: flights to it would leave the window.
 */
function paneOutside(): boolean {
  const { payload, target, desktopPreview, drawnOnDesktop } = useDragStore.getState();
  if (payload?.kind !== "tab") return false;
  const leaving = target?.kind === "outside" || target?.kind === "window";
  return drawnOnDesktop || (leaving && desktopPreview);
}

function union(first: ScreenRect | null, second: ScreenRect | null): ScreenRect | null {
  if (!first || !second) return first ?? second;
  const left = Math.min(first.left, second.left);
  const top = Math.min(first.top, second.top);
  const right = Math.max(first.left + first.width, second.left + second.width);
  const bottom = Math.max(first.top + first.height, second.top + second.height);
  return { left, top, width: right - left, height: bottom - top };
}

function sameRect(first: ScreenRect | null, second: ScreenRect | null): boolean {
  return (
    first === second ||
    (!!first &&
      !!second &&
      first.left === second.left &&
      first.top === second.top &&
      first.width === second.width &&
      first.height === second.height)
  );
}

/** The screens this window and the dragging pointer are on, which the flights cross. */
function wantedRegion(): ScreenRect | null {
  const area = thisWindowArea();
  if (!area) return null;
  const rects: ScreenRect[] = [area];
  const { pointer, target } = useDragStore.getState();
  const screen = target?.kind === "outside" ? target.screen : onScreen(pointer);
  if (screen) rects.push({ left: screen.x, top: screen.y, width: 1, height: 1 });
  return screensCovering(rects);
}

function drawingOf({
  id,
  startedAt,
  icons,
  badge,
  landing,
  target,
  ring,
  firstLanding,
  total,
}: Flight): FlightDrawing {
  return { id, startedAt, icons, badge, landing, target, ring, firstLanding, total };
}

/** The system icons the flights show, at every size this window has them. */
function iconsOf(flights: readonly Flight[]): Record<string, string | null> {
  const wanted = new Set(
    flights.flatMap((flight) =>
      flight.icons.flatMap((icon) => systemIconLookup(icon.subject)?.key ?? []),
    ),
  );
  if (wanted.size === 0) return {};
  return Object.fromEntries(
    Object.entries(useSystemIconStore.getState().icons).filter(([key]) =>
      wanted.has(key.slice(key.indexOf(":") + 1)),
    ),
  );
}

function hand(flights: readonly Flight[], area: { left: number; top: number; scale: number }) {
  generation += 1;
  drawn.set(
    generation,
    flights.map((flight) => flight.id),
  );
  const root = document.documentElement;
  const { appearance } = useSettingsStore.getState().settings;
  const drawing: OverlayDrawing = {
    generation,
    flights: flights.map((flight) => ({
      drawing: drawingOf(flight),
      shifts: latest.get(flight.id) ?? STILL,
    })),
    window: area,
    look: { rootStyle: root.style.cssText, theme: root.dataset.theme ?? null },
    systemIcons: appearance.systemIcons,
    icons: iconsOf(flights),
  };
  void flightOverlay.update(drawing, region).catch(() => undefined);
}

function takeBack() {
  region = null;
  drawn.clear();
  void flightOverlay.update(null, null).catch(() => undefined);
}

/** Hands over the flights under way while a pane is outside, and those that start meanwhile. */
function sync(): void {
  const { flights } = useFlightStore.getState();
  const alive = new Set(flights.map((flight) => flight.id));
  for (const id of latest.keys()) if (!alive.has(id)) latest.delete(id);
  let changed = false;
  for (const id of handed) {
    if (alive.has(id)) continue;
    handed.delete(id);
    changed = true;
  }
  const area = thisWindowArea();
  if (available && area && paneOutside()) {
    for (const flight of flights) {
      if (handed.has(flight.id)) continue;
      handed.add(flight.id);
      changed = true;
    }
  }
  const grown = handed.size > 0 ? union(region, wantedRegion()) : null;
  const moved = !sameRect(grown, region);
  region = grown;
  if (!changed && !moved) return;
  if (handed.size === 0 || !area || !region) {
    if (changed) takeBack();
    return;
  }
  hand(
    flights.filter((flight) => handed.has(flight.id)),
    area,
  );
}

function send(): void {
  sendTimer = null;
  if (unsent.size === 0) return;
  const shifts = Object.fromEntries(unsent);
  unsent = new Map();
  const owner = getCurrentWindow().label;
  void emitTo(FLIGHT_OVERLAY_WINDOW, FLIGHT_OVERLAY_FOLLOW_EVENT, { owner, shifts }).catch(
    () => undefined,
  );
}

function sameShifts(first: FlightShifts | undefined, second: FlightShifts): boolean {
  if (!first) return false;
  const near = (one: number, other: number) => Math.abs(one - other) < 0.05;
  return (
    near(first.from.x, second.from.x) &&
    near(first.from.y, second.from.y) &&
    near(first.to.x, second.to.x) &&
    near(first.to.y, second.to.y)
  );
}

/**
 * Notes how far a flight's ends have moved; those of flights handed over go to the overlay, all
 * of a frame's together once it is drawn.
 */
export function noteShifts(id: number, shifts: FlightShifts): void {
  if (sameShifts(latest.get(id), shifts)) return;
  latest.set(id, shifts);
  if (!handed.has(id)) return;
  unsent.set(id, shifts);
  sendTimer ??= window.setTimeout(send);
}

/** Leaves out the flights the overlay shows, a frame after it has drawn them. */
function shown(upTo: number): void {
  const ids = [...drawn].flatMap(([sent, flights]) => (sent <= upTo ? flights : []));
  for (const sent of [...drawn.keys()]) if (sent <= upTo) drawn.delete(sent);
  requestAnimationFrame(() =>
    requestAnimationFrame(() => {
      const left = ids.filter((id) => handed.has(id));
      if (left.length === 0) return;
      useFlightStore.setState(({ onDesktop }) => ({ onDesktop: new Set([...onDesktop, ...left]) }));
    }),
  );
}

/**
 * Opens the overlay as a tab drag starts while files fly or transfers run, so it is ready when
 * the pane first reaches past the edge.
 */
function prepareFor(dragging: boolean, wasDragging: boolean): void {
  if (!available || !dragging || wasDragging) return;
  if (!useSettingsStore.getState().settings.appearance.transferAnimation) return;
  const flying = useFlightStore.getState().flights.length > 0;
  if (!flying && isSettled(useTransferStore.getState().snapshot.stats)) return;
  void flightOverlay.prepare().catch(() => undefined);
}

/** Starts handing flights over while panes are dragged outside; returns a function to stop. */
export function startFlightOverlay(): () => void {
  let stopped = false;
  void flightOverlay
    .available()
    .then((answer) => {
      available = answer && !stopped;
      sync();
    })
    .catch(() => undefined);
  const listening = onFlightOverlayShown(shown);
  const unsubscribeDrag = useDragStore.subscribe((state, previous) => {
    prepareFor(state.payload?.kind === "tab", previous.payload?.kind === "tab");
    if (
      state.payload !== previous.payload ||
      state.target !== previous.target ||
      state.pointer !== previous.pointer ||
      state.drawnOnDesktop !== previous.drawnOnDesktop
    ) {
      sync();
    }
  });
  const unsubscribeFlights = useFlightStore.subscribe((state, previous) => {
    if (state.flights !== previous.flights) sync();
  });
  return () => {
    stopped = true;
    available = false;
    unsubscribeDrag();
    unsubscribeFlights();
    void listening.then((unlisten) => unlisten()).catch(() => undefined);
    if (sendTimer !== null) window.clearTimeout(sendTimer);
    if (handed.size > 0) {
      handed.clear();
      takeBack();
    }
  };
}
