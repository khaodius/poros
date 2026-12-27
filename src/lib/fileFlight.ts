// Plans the file icons that fly from one pane to another. Each finished file hops out of its row,
// arcs across the window and settles into the row it now has where it went; a burst of files
// too large to send one by one goes as a pile that lands on a heap and sinks in. Pure, so the
// paths are testable; `components/FileFlights.tsx` plays them.

import type { IconSubject } from "./systemIcons";

export interface Point {
  x: number;
  y: number;
}

export interface Box {
  left: number;
  top: number;
  width: number;
  height: number;
}

/** One moment of an icon's flight; positions are the icon's center in window coordinates. */
export interface FlightFrame {
  /** From 0 to 1 through the icon's own duration. */
  offset: number;
  x: number;
  y: number;
  rotate: number;
  scaleX: number;
  scaleY: number;
  opacity: number;
}

export interface IconPath {
  frames: FlightFrame[];
  /** Milliseconds after the flight starts. */
  delay: number;
  duration: number;
}

export interface FlyingIcon {
  subject: IconSubject;
  path: IconPath;
}

/** What a flight draws, which another window can draw just as well. */
export interface FlightDrawing {
  id: number;
  /** When it started, on `flightClock`. */
  startedAt: number;
  icons: FlyingIcon[];
  /** How many items the pile stands for, shown on it when more than one. */
  badge: { text: string; path: IconPath } | null;
  landing: Point;
  /** What the files land in, lit up as they arrive. */
  target: Box | null;
  /** A ring spreads where piles land, and files that land on a folder or a pane. */
  ring: boolean;
  firstLanding: number;
  total: number;
}

/**
 * What a window hands the flight overlay to draw: its flights, as they are drawn in it, and
 * what the overlay needs to draw them in the same place and look.
 */
export interface OverlayDrawing {
  /** Counts up with each drawing a window hands over; the overlay says which it shows. */
  generation: number;
  flights: { drawing: FlightDrawing; shifts: FlightShifts }[];
  /** Where the window's content is on screen, in physical pixels, and how much it scales. */
  window: { left: number; top: number; scale: number };
  /** The window's theme: the custom properties on its document element, and its name. */
  look: { rootStyle: string; theme: string | null };
  systemIcons: boolean;
  /** The system icons the flights show, by `iconCacheKey`, so they show at once. */
  icons: Record<string, string | null>;
}

/** A part of the screen, in physical pixels. */
export interface ScreenRegion {
  left: number;
  top: number;
  width: number;
  height: number;
}

/** What the flight overlay is told of a window's drawing, and where the overlay is now. */
export interface OverlayUpdate {
  owner: string;
  drawing: OverlayDrawing | null;
  region: ScreenRegion | null;
}

/** What the flight overlay finds as its page loads. */
export interface OverlayStart {
  region: ScreenRegion | null;
  drawings: { owner: string; drawing: OverlayDrawing }[];
}

/** How far each flight's ends have moved, as a window reports them once a frame. */
export interface OverlayFollow {
  owner: string;
  shifts: Record<number, FlightShifts>;
}

export const MAX_FLIGHT_ICONS = 24;
/** A file or two still makes a pile, of copies of their icons. */
const MIN_PILE = 4;
/** Folders spill some of what they hold, as plain file icons. */
const FOLDER_PILE = 8;
/** All icons have left within this, however many there are. */
const MAX_STAGGER_MILLIS = 360;
const MAX_STAGGER_STEP_MILLIS = 34;
const SPACING = { across: 13, up: 8 };
/** The heap that forms beside the files before they leave is tighter than the one they land in. */
const GATHER_SCALE = 0.7;
const ARC_STEPS = 10;

/** Where each phase ends, through an icon's duration. */
const PHASES = {
  popped: 0.1,
  gathered: 0.24,
  landed: 0.72,
  squashed: 0.78,
  rebound: 0.84,
  settled: 0.9,
};

/**
 * How far through its arc an icon is when the row it lands in starts to show. The eased arc has
 * all but arrived by then, a few pixels short of the row, so the row fades in as the icon
 * touches down and is whole as it squashes into it.
 */
const REVEAL_THROUGH_ARC = 0.9;

const SPILLED_FILE: IconSubject = { name: "file", kind: "file" };

/** When the row an icon lands in starts to show, from the start of its flight. */
function revealTime(path: IconPath): number {
  const through = PHASES.gathered + (PHASES.landed - PHASES.gathered) * REVEAL_THROUGH_ARC;
  return Math.round(path.delay + path.duration * through);
}

/** A small, seeded generator, so a flight's scatter can be reproduced. */
export function seededRandom(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let mixed = state;
    mixed = Math.imul(mixed ^ (mixed >>> 15), mixed | 1);
    mixed ^= mixed + Math.imul(mixed ^ (mixed >>> 7), mixed | 61);
    return ((mixed ^ (mixed >>> 14)) >>> 0) / 4294967296;
  };
}

/**
 * The icons the pile is made of: the entries' own, spread evenly over them when there are more
 * than fit. A pile of fewer is filled out with copies, and folders add plain files.
 */
export function pileOf(entries: readonly IconSubject[]): IconSubject[] {
  if (entries.length === 0) return [];
  const picked =
    entries.length <= MAX_FLIGHT_ICONS
      ? [...entries]
      : Array.from(
          { length: MAX_FLIGHT_ICONS },
          (_, index) => entries[Math.floor((index * entries.length) / MAX_FLIGHT_ICONS)],
        );
  const holdsFolders = picked.some(
    (entry) => entry.kind === "dir" || (entry.kind === "symlink" && entry.linkTarget === "dir"),
  );
  const wanted = holdsFolders ? FOLDER_PILE : MIN_PILE;
  const pile = [...picked];
  for (let index = 0; pile.length < wanted; index++) {
    pile.push(holdsFolders ? SPILLED_FILE : picked[index % picked.length]);
  }
  return pile;
}

/**
 * Offsets of a heap of `count` icons from its center, bottom row first: each row holds one fewer
 * than the row under it, like a pile of paper.
 */
export function heapOffsets(count: number, random: () => number): Point[] {
  let base = 1;
  while ((base * (base + 1)) / 2 < count) base++;
  const rowSizes: number[] = [];
  for (let left = count; left > 0; left -= rowSizes[rowSizes.length - 1]) {
    rowSizes.push(Math.min(Math.max(1, base - rowSizes.length), left));
  }
  const offsets: Point[] = [];
  rowSizes.forEach((inRow, row) => {
    for (let slot = 0; slot < inRow; slot++) {
      offsets.push({
        x: (slot - (inRow - 1) / 2) * SPACING.across + (random() - 0.5) * 6,
        y: ((rowSizes.length - 1) / 2 - row) * SPACING.up + (random() - 0.5) * 4,
      });
    }
  });
  return offsets;
}

function easeInOut(progress: number): number {
  return progress < 0.5 ? 4 * progress ** 3 : 1 - (-2 * progress + 2) ** 3 / 2;
}

function quadratic(from: Point, control: Point, to: Point, progress: number): Point {
  const rest = 1 - progress;
  return {
    x: rest * rest * from.x + 2 * rest * progress * control.x + progress * progress * to.x,
    y: rest * rest * from.y + 2 * rest * progress * control.y + progress * progress * to.y,
  };
}

function centerOf(points: readonly Point[]): Point {
  const sum = points.reduce((total, point) => ({ x: total.x + point.x, y: total.y + point.y }), {
    x: 0,
    y: 0,
  });
  return { x: sum.x / points.length, y: sum.y / points.length };
}

export interface FlightPlanInput {
  /** Where each icon starts, such as its file's row; fewer than the icons are reused in turn. */
  sources: readonly Point[];
  landing: Point;
  count: number;
  random: () => number;
}

interface ArcPath {
  start: Point;
  /** Where the icon hops to before it sets off. */
  gathered: Point;
  landed: Point;
  /** Where the icon sinks to once it has landed, and how large it is there. */
  sunk: Point;
  sunkScale: number;
  lift: number;
  tilt: number;
  spin: number;
}

/** An icon's frames: pop out, hop, arc over, land with a squash and a bounce, then sink in. */
function arcFrames({
  start,
  gathered,
  landed,
  sunk,
  sunkScale,
  lift,
  tilt,
  spin,
}: ArcPath): FlightFrame[] {
  const control = {
    x: (gathered.x + landed.x) / 2,
    y: Math.min(gathered.y, landed.y) - lift,
  };
  const resting = tilt + spin;
  const frames: FlightFrame[] = [
    { offset: 0, ...start, rotate: 0, scaleX: 0.4, scaleY: 0.4, opacity: 0 },
    { offset: PHASES.popped, ...start, rotate: tilt / 3, scaleX: 1.1, scaleY: 1.1, opacity: 1 },
    { offset: PHASES.gathered, ...gathered, rotate: tilt, scaleX: 1, scaleY: 1, opacity: 1 },
  ];
  for (let index = 1; index <= ARC_STEPS; index++) {
    const progress = easeInOut(index / ARC_STEPS);
    const swell = Math.sin(progress * Math.PI) * 0.3;
    frames.push({
      offset: PHASES.gathered + ((PHASES.landed - PHASES.gathered) * index) / ARC_STEPS,
      ...quadratic(gathered, control, landed, progress),
      rotate: tilt + spin * progress,
      scaleX: 1 + swell,
      scaleY: 1 + swell,
      opacity: 1,
    });
  }
  frames.push(
    { offset: PHASES.squashed, ...landed, rotate: resting, scaleX: 1.3, scaleY: 0.7, opacity: 1 },
    {
      offset: PHASES.rebound,
      x: landed.x,
      y: landed.y - 3,
      rotate: resting,
      scaleX: 0.92,
      scaleY: 1.12,
      opacity: 1,
    },
    { offset: PHASES.settled, ...landed, rotate: resting, scaleX: 1, scaleY: 1, opacity: 1 },
    { offset: 1, ...sunk, rotate: resting, scaleX: sunkScale, scaleY: sunkScale, opacity: 0 },
  );
  return frames;
}

function liftFor(distance: number): number {
  return Math.min(220, Math.max(60, distance * 0.35));
}

/** Every icon's path, plus one for the count badge riding at the heap's middle. */
export function planFlight({ sources, landing, count, random }: FlightPlanInput): {
  icons: IconPath[];
  badge: IconPath;
  /** When the first icon lands, from the start. */
  firstLanding: number;
  /** When what the pile lands in starts to show. */
  reveal: number;
  total: number;
} {
  const origin = centerOf(sources);
  const distance = Math.hypot(landing.x - origin.x, landing.y - origin.y);
  const lift = liftFor(distance);
  const baseDuration = Math.min(1300, Math.max(900, 900 + (distance / 2000) * 400));
  const step = Math.min(MAX_STAGGER_STEP_MILLIS, MAX_STAGGER_MILLIS / Math.max(1, count));
  const landingHeap = heapOffsets(count, random);
  // The heap leans the way the files travel.
  const lean = Math.sign(landing.x - origin.x) || 1;
  const sinkInto = (landed: Point): Point => ({
    x: landing.x + (landed.x - landing.x) * 0.3,
    y: landing.y + (landed.y - landing.y) * 0.3 + 4,
  });

  const icons = landingHeap.map((offset, index): IconPath => {
    const start = sources[index % sources.length];
    const gathered = {
      x: origin.x + offset.x * GATHER_SCALE,
      y: origin.y + offset.y * GATHER_SCALE - 14,
    };
    const landed = { x: landing.x + offset.x, y: landing.y + offset.y };
    const tilt = (random() - 0.5) * 50;
    const spin = lean * (180 + random() * 180) * (random() < 0.25 ? -1 : 1);
    return {
      frames: arcFrames({
        start,
        gathered,
        landed,
        sunk: sinkInto(landed),
        sunkScale: 0.25,
        lift,
        tilt,
        spin,
      }),
      delay: Math.round(index * step),
      duration: Math.round(baseDuration + (random() - 0.5) * 120),
    };
  });

  const top = Math.min(0, ...landingHeap.map((offset) => offset.y)) - 18;
  const badgeLanded = { x: landing.x, y: landing.y + top };
  const badge: IconPath = {
    frames: arcFrames({
      start: origin,
      gathered: { x: origin.x, y: origin.y + top },
      landed: badgeLanded,
      sunk: sinkInto(badgeLanded),
      sunkScale: 0.25,
      lift,
      tilt: 0,
      spin: 0,
    }),
    delay: Math.round(((count - 1) * step) / 2),
    duration: Math.round(baseDuration),
  };

  const firstLanding = icons.length > 0 ? icons[0].delay + icons[0].duration * PHASES.landed : 0;
  const total = Math.max(
    badge.delay + badge.duration,
    ...icons.map((icon) => icon.delay + icon.duration),
  );
  const reveal = icons.length > 0 ? revealTime(icons[0]) : 0;
  return { icons, badge, firstLanding: Math.round(firstLanding), reveal, total };
}

export interface ArrivalPlanInput {
  /** Where the file leaves from: its row's icon, or the middle of the pane it is in. */
  source: Point;
  /** The icon of the row it now has, or the folder it went into. */
  landing: Point;
  /** How large the row's icon is next to a flying one, which shrinks to it as it lands. */
  landingScale: number;
  /** Milliseconds to wait before it leaves, so files done together leave one after another. */
  delay: number;
  random: () => number;
}

/**
 * One finished file's hop from where it came from to the row it has where it went: quicker
 * than a pile, with a single flip that leaves it upright, so it settles into the row's icon.
 */
export function planArrival({ source, landing, landingScale, delay, random }: ArrivalPlanInput): {
  path: IconPath;
  firstLanding: number;
  /** When the row it lands in starts to show. */
  reveal: number;
  total: number;
} {
  const distance = Math.hypot(landing.x - source.x, landing.y - source.y);
  const duration = Math.round(Math.min(900, Math.max(640, 640 + (distance / 2000) * 260)));
  const lean = Math.sign(landing.x - source.x) || 1;
  const tilt = (random() - 0.5) * 24;
  const path: IconPath = {
    frames: arcFrames({
      start: source,
      gathered: { x: source.x, y: source.y - 14 },
      landed: landing,
      sunk: landing,
      sunkScale: landingScale,
      lift: Math.min(160, liftFor(distance)),
      tilt,
      // One whole turn from the tilt it leaves at, so it lands upright.
      spin: lean * 360 - tilt,
    }),
    delay: Math.round(delay),
    duration,
  };
  return {
    path,
    firstLanding: Math.round(path.delay + duration * PHASES.landed),
    reveal: revealTime(path),
    total: path.delay + duration,
  };
}

/**
 * How far an icon has come from the pane it left toward what it lands in, `elapsed` after its
 * flight started: none while it pops out and hops, all once it is down, and in between eased as
 * its arc is. A flight keeps to both ends by these shares should either move on the way.
 */
export function landingShare(path: IconPath, elapsed: number): number {
  const leaves = path.delay + path.duration * PHASES.gathered;
  const lands = path.delay + path.duration * PHASES.landed;
  if (elapsed <= leaves) return 0;
  if (elapsed >= lands) return 1;
  return easeInOut((elapsed - leaves) / (lands - leaves));
}

/** How far both ends of a flight have moved since it was planned. */
export interface FlightShifts {
  from: Point;
  to: Point;
}

export const STILL: FlightShifts = { from: { x: 0, y: 0 }, to: { x: 0, y: 0 } };

/** Where an icon `share` of the way to landing is moved to, as both ends moved by `shifts`. */
export function shiftAt({ from, to }: FlightShifts, share: number): Point {
  return { x: from.x + (to.x - from.x) * share, y: from.y + (to.y - from.y) * share };
}

/**
 * Milliseconds on a clock every window reads alike, so a flight one window planned plays in step
 * in another.
 */
export function flightClock(): number {
  return performance.timeOrigin + performance.now();
}

/** A frame as a Web Animations keyframe; `size` is the icon's, to move its center. */
export function toKeyframe(frame: FlightFrame, size: number): Keyframe {
  const half = size / 2;
  const round = (value: number) => Math.round(value * 100) / 100;
  return {
    offset: frame.offset,
    opacity: frame.opacity,
    transform:
      `translate(${round(frame.x - half)}px, ${round(frame.y - half)}px) ` +
      `rotate(${round(frame.rotate)}deg) scale(${round(frame.scaleX)}, ${round(frame.scaleY)})`,
  };
}

/** The middle of a box, nudged up a little where a pile looks settled. */
export function boxCenter(box: Box, height = 0.5): Point {
  return { x: box.left + box.width / 2, y: box.top + box.height * height };
}

export function intersects(inner: Box, outer: Box): boolean {
  return (
    inner.width > 0 &&
    inner.height > 0 &&
    inner.left < outer.left + outer.width &&
    inner.left + inner.width > outer.left &&
    inner.top < outer.top + outer.height &&
    inner.top + inner.height > outer.top
  );
}
