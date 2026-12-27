import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  type CSSProperties,
  type ReactNode,
  type RefObject,
} from "react";
import { createPortal } from "react-dom";
import {
  flightClock,
  STILL,
  toKeyframe,
  type FlightDrawing,
  type IconPath,
  type Point,
} from "../lib/fileFlight";
import {
  endFlight,
  FLIGHT_ICON_LOOKUP_SIZE,
  FLIGHT_ICON_SIZE,
  revealRows,
  useFlightStore,
  type Flight,
  type FlightAnchor,
} from "../state/fileFlight";
import { noteShifts } from "../state/flightOverlay";
import { FileIcon } from "./FileIcon";
import { emptyParts, placeParts, setPart, type FlightParts, type PartKey } from "./flightParts";

const BADGE_SIZE = 24;
const RING_MILLIS = 520;
const FLASH_MILLIS = 700;
/** How quickly a flight glides after a row that moves, as when rows listed above push it down. */
const FOLLOW_MILLIS = 50;

/** File icons in flight between panes, above everything else in the window. */
export function FileFlights() {
  const flights = useFlightStore((state) => state.flights);
  const onDesktop = useFlightStore((state) => state.onDesktop);
  if (flights.length === 0) return null;
  return createPortal(
    <FlightLayer>
      {flights.map((flight) => (
        <FlightView key={flight.id} flight={flight} onDesktop={onDesktop.has(flight.id)} />
      ))}
    </FlightLayer>,
    document.body,
  );
}

/**
 * Open dialogs sit in the browser's top layer, above any z-index, so the layer joins it as a
 * popover to fly over them too, as the demo in Settings does.
 */
function FlightLayer({ children }: { children: ReactNode }) {
  const ref = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const layer = ref.current;
    if (!layer || typeof layer.showPopover !== "function") return;
    layer.showPopover();
    return () => {
      if (layer.matches(":popover-open")) layer.hidePopover();
    };
  }, []);
  return (
    <div ref={ref} className="file-flights" popover="manual" aria-hidden>
      {children}
    </div>
  );
}

const FlightView = memo(function FlightView({
  flight,
  onDesktop,
}: {
  flight: Flight;
  /** A window on the desktop draws it, out past this window's edge too. */
  onDesktop: boolean;
}) {
  useEffect(() => {
    const timer = window.setTimeout(() => endFlight(flight.id), flight.total + 40);
    return () => window.clearTimeout(timer);
  }, [flight.id, flight.total]);

  // Timed from the commit that starts the icons' animations, so the rows show as they land.
  useLayoutEffect(() => {
    if (flight.reveals.length === 0) return;
    const timer = window.setTimeout(() => revealRows(flight.reveals), flight.reveal);
    return () => window.clearTimeout(timer);
  }, [flight.reveals, flight.reveal]);

  const parts = useRef<FlightParts>(emptyParts());
  const onPart = useCallback(
    (key: PartKey, element: HTMLDivElement | null) => setPart(parts.current, key, element),
    [],
  );
  useFollowAnchors(flight, parts);
  return <FlightBody flight={flight} onPart={onPart} hidden={onDesktop} />;
});

/** How far an anchor has moved since its flight was planned; null while it is off the page. */
function anchorShift(anchor: FlightAnchor): Point | null {
  if (!anchor.element.isConnected) return null;
  const { left, top, width, height } = anchor.element.getBoundingClientRect();
  if (width === 0 && height === 0) return null;
  return { x: left - anchor.at.x, y: top - anchor.at.y };
}

/**
 * Where a flight shows an end that has moved: right with a pane being dragged, which goes with
 * the pointer, gliding after a row that moved by itself, as one does when rows listed above push
 * it down; where it was last while the anchor is gone, as a pane dragged into its own window is.
 */
function followed(shown: Point, anchor: FlightAnchor | null, blend: number): Point {
  const wanted = anchor && anchorShift(anchor);
  if (!wanted) return shown;
  if (anchor.element.closest(".tab-panel.is-floating")) return wanted;
  return { x: shown.x + (wanted.x - shown.x) * blend, y: shown.y + (wanted.y - shown.y) * blend };
}

/**
 * Keeps a flight to the pane it leaves and what it lands in, should either move on the way: a
 * reload lists rows above the one it lands in, the list scrolls, or a pane is dragged about.
 */
function useFollowAnchors(flight: Flight, parts: RefObject<FlightParts>): void {
  useLayoutEffect(() => {
    const { from, to } = flight.anchors;
    if (!from && !to) return;
    let shown = STILL;
    let previous = flightClock();
    let frame = 0;
    const step = () => {
      const now = flightClock();
      const blend = 1 - Math.exp(-(now - previous) / FOLLOW_MILLIS);
      previous = now;
      const next = { from: followed(shown.from, from, blend), to: followed(shown.to, to, blend) };
      if (next.from !== shown.from || next.to !== shown.to) noteShifts(flight.id, next);
      shown = next;
      const elapsed = now - flight.startedAt;
      placeParts(parts.current, flight, elapsed, shown);
      if (elapsed < flight.total) frame = window.requestAnimationFrame(step);
    };
    frame = window.requestAnimationFrame(step);
    return () => window.cancelAnimationFrame(frame);
  }, [flight, parts]);
}

/** A flight as drawn: the flash and ring where it lands, and its icons and count on the way. */
export function FlightBody({
  flight,
  onPart,
  hidden = false,
}: {
  flight: FlightDrawing;
  /** Takes the parts that move as the flight's ends do, for `placeParts`. */
  onPart: (key: PartKey, element: HTMLDivElement | null) => void;
  hidden?: boolean;
}) {
  const { landing, target, firstLanding, startedAt } = flight;
  return (
    <div className={`flight-track ${hidden ? "is-hidden" : ""}`}>
      <div ref={(element) => onPart("landing", element)} className="flight-anchor">
        {target && (
          <Animated
            className="flight-flash"
            style={{
              left: target.left,
              top: target.top,
              width: target.width,
              height: target.height,
            }}
            keyframes={[{ opacity: 0 }, { opacity: 1, offset: 0.25 }, { opacity: 0 }]}
            timing={{ delay: firstLanding, duration: FLASH_MILLIS, easing: "ease-out" }}
            startedAt={startedAt}
          />
        )}
        {flight.ring && (
          <Animated
            className="flight-ring"
            style={{ left: landing.x, top: landing.y }}
            keyframes={[
              { opacity: 0, transform: "translate(-50%, -50%) scale(0.3)" },
              { opacity: 0.7, transform: "translate(-50%, -50%) scale(0.45)", offset: 0.1 },
              { opacity: 0, transform: "translate(-50%, -50%) scale(1.8)" },
            ]}
            timing={{
              delay: firstLanding,
              duration: RING_MILLIS,
              easing: "cubic-bezier(0.2, 0, 0, 1)",
            }}
            startedAt={startedAt}
          />
        )}
      </div>
      {flight.icons.map((icon, index) => (
        <div key={index} ref={(element) => onPart(index, element)} className="flight-anchor">
          <FlyingPath
            className="flight-icon"
            path={icon.path}
            size={FLIGHT_ICON_SIZE}
            startedAt={startedAt}
          >
            <FileIcon entry={icon.subject} size={FLIGHT_ICON_LOOKUP_SIZE} />
          </FlyingPath>
        </div>
      ))}
      {flight.badge && (
        <div ref={(element) => onPart("badge", element)} className="flight-anchor">
          <FlyingPath
            className="flight-badge"
            path={flight.badge.path}
            size={BADGE_SIZE}
            startedAt={startedAt}
          >
            {flight.badge.text}
          </FlyingPath>
        </div>
      )}
    </div>
  );
}

function FlyingPath({
  className,
  path,
  size,
  startedAt,
  children,
}: {
  className: string;
  path: IconPath;
  size: number;
  startedAt: number;
  children: ReactNode;
}) {
  const keyframes = path.frames.map((frame) => toKeyframe(frame, size));
  return (
    <Animated
      className={className}
      keyframes={keyframes}
      timing={{ delay: path.delay, duration: path.duration, easing: "linear" }}
      startedAt={startedAt}
    >
      {children}
    </Animated>
  );
}

interface AnimatedProps {
  className: string;
  style?: CSSProperties;
  keyframes: Keyframe[];
  timing: { delay: number; duration: number; easing: string };
  /** When the flight started, on `flightClock`: one drawn late picks up where it is by now. */
  startedAt: number;
  children?: ReactNode;
}

/** An element that plays its keyframes once, from when its flight started. */
function Animated({ className, style, keyframes, timing, startedAt, children }: AnimatedProps) {
  const ref = useRef<HTMLDivElement>(null);
  const played = useRef({ keyframes, timing, startedAt });
  useLayoutEffect(() => {
    const element = ref.current;
    if (!element) return;
    const { keyframes, timing, startedAt } = played.current;
    const animation = element.animate(keyframes, { ...timing, fill: "both" });
    animation.currentTime = Math.max(0, flightClock() - startedAt);
    return () => animation.cancel();
  }, []);
  return (
    <div ref={ref} className={className} style={{ ...style, opacity: 0 }}>
      {children}
    </div>
  );
}
