// The parts of a drawn flight that move as the pane it leaves and what it lands in move, shared
// by the window the flight starts in and the flight overlay.

import {
  landingShare,
  shiftAt,
  type FlightDrawing,
  type FlightShifts,
  type Point,
} from "../lib/fileFlight";

/** The elements that move as both ends of a flight do, set by `FlightBody`. */
export interface FlightParts {
  /** The flash and the ring, where the files land. */
  landing: HTMLDivElement | null;
  icons: (HTMLDivElement | null)[];
  badge: HTMLDivElement | null;
  /** The transforms last set, so frames that change nothing write nothing. */
  placed: Map<HTMLElement, string>;
}

/** Names a part: the landing, the count badge, or the icon at that index. */
export type PartKey = "landing" | "badge" | number;

export function emptyParts(): FlightParts {
  return { landing: null, icons: [], badge: null, placed: new Map() };
}

export function setPart(parts: FlightParts, key: PartKey, element: HTMLDivElement | null): void {
  if (key === "landing") parts.landing = element;
  else if (key === "badge") parts.badge = element;
  else parts.icons[key] = element;
}

function place(parts: FlightParts, element: HTMLElement | null, shift: Point): void {
  if (!element) return;
  const transform = `translate(${shift.x.toFixed(1)}px, ${shift.y.toFixed(1)}px)`;
  if (parts.placed.get(element) === transform) return;
  parts.placed.set(element, transform);
  element.style.transform = transform;
}

/**
 * Moves a flight's parts for both of its ends having moved by `shifts`, `elapsed` into it: each
 * icon keeps to the pane it left until it sets off, then to what it lands in, the more the
 * nearer it is to landing, so it curves toward where that is now and lands right on it.
 */
export function placeParts(
  parts: FlightParts,
  flight: FlightDrawing,
  elapsed: number,
  shifts: FlightShifts,
): void {
  place(parts, parts.landing, shifts.to);
  flight.icons.forEach((icon, index) => {
    place(parts, parts.icons[index] ?? null, shiftAt(shifts, landingShare(icon.path, elapsed)));
  });
  if (flight.badge) {
    place(parts, parts.badge, shiftAt(shifts, landingShare(flight.badge.path, elapsed)));
  }
}
