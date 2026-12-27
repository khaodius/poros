import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type RefObject,
} from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  flightClock,
  STILL,
  type FlightDrawing,
  type FlightShifts,
  type OverlayDrawing,
  type OverlayFollow,
  type OverlayUpdate,
  type ScreenRegion,
} from "../lib/fileFlight";
import { FLIGHT_OVERLAY_EVENT, FLIGHT_OVERLAY_FOLLOW_EVENT, flightOverlay } from "../lib/ipc";
import { useSettingsStore } from "../state/settingsStore";
import { useSystemIconStore } from "../state/systemIconStore";
import { FlightBody } from "./FileFlights";
import { emptyParts, placeParts, setPart, type FlightParts, type PartKey } from "./flightParts";

/** How far each flight's ends have moved, by window and then by flight. */
type Follows = Map<string, Map<number, FlightShifts>>;

/** Takes on the look of the window whose flights it draws, and its choice of icons. */
function applyLook(drawing: OverlayDrawing): void {
  const root = document.documentElement;
  root.style.cssText = drawing.look.rootStyle;
  if (drawing.look.theme) root.dataset.theme = drawing.look.theme;
  else delete root.dataset.theme;
  useSystemIconStore.setState(({ icons }) => ({ icons: { ...icons, ...drawing.icons } }));
  const { settings } = useSettingsStore.getState();
  if (settings.appearance.systemIcons !== drawing.systemIcons) {
    useSettingsStore.setState({
      settings: {
        ...settings,
        appearance: { ...settings.appearance, systemIcons: drawing.systemIcons },
      },
    });
  }
}

/** Notes the moves a drawing was handed over with, unless newer ones came first. */
function seedFollows(follows: Follows, owner: string, drawing: OverlayDrawing): void {
  const known = follows.get(owner) ?? new Map<number, FlightShifts>();
  const alive = new Set(drawing.flights.map(({ drawing: flight }) => flight.id));
  for (const id of known.keys()) if (!alive.has(id)) known.delete(id);
  for (const { drawing: flight, shifts } of drawing.flights) {
    if (!known.has(flight.id)) known.set(flight.id, shifts);
  }
  follows.set(owner, known);
}

/**
 * The page of the flight overlay: a see-through window above every other, which the pointer
 * goes through, where the flights a window hands over cross the desktop to a pane dragged out
 * past that window's edge. Each window's flights are drawn in its own coordinates, moved and
 * scaled onto the part of the screen its content covers, so they land where it measured. The
 * window shows once it has drawn them.
 */
export function FlightOverlay() {
  const [region, setRegion] = useState<ScreenRegion | null>(null);
  const [drawings, setDrawings] = useState<ReadonlyMap<string, OverlayDrawing>>(new Map());
  const [scale, setScale] = useState(window.devicePixelRatio || 1);
  const follows = useRef<Follows>(new Map());

  useLayoutEffect(() => {
    document.documentElement.classList.add("is-see-through");
  }, []);

  useEffect(() => {
    const rescale = () => setScale(window.devicePixelRatio || 1);
    window.addEventListener("resize", rescale);
    return () => window.removeEventListener("resize", rescale);
  }, []);

  useEffect(() => {
    const current = getCurrentWindow();
    const take = (owner: string, drawing: OverlayDrawing | null) => {
      if (drawing) {
        seedFollows(follows.current, owner, drawing);
        applyLook(drawing);
      } else {
        follows.current.delete(owner);
      }
      setDrawings((previous) => {
        const next = new Map(previous);
        if (drawing) next.set(owner, drawing);
        else next.delete(owner);
        return next;
      });
    };
    const listening = Promise.all([
      current.listen<OverlayUpdate>(FLIGHT_OVERLAY_EVENT, ({ payload }) => {
        setRegion(payload.region);
        take(payload.owner, payload.drawing);
      }),
      current.listen<OverlayFollow>(FLIGHT_OVERLAY_FOLLOW_EVENT, ({ payload }) => {
        const known = follows.current.get(payload.owner);
        if (!known) return;
        for (const [id, shifts] of Object.entries(payload.shifts)) known.set(Number(id), shifts);
      }),
    ]);
    void listening
      .then(() => flightOverlay.ready())
      .then((start) => {
        setRegion(start.region);
        for (const { owner, drawing } of start.drawings) take(owner, drawing);
      })
      .catch(() => undefined);
    return () => void listening.then((stops) => stops.forEach((stop) => stop()));
  }, []);

  // Shown once the flights are drawn, so it never comes up empty; each window then leaves out
  // the flights it handed over.
  useEffect(() => {
    if (drawings.size === 0 || !region) return;
    const shown = Object.fromEntries(
      [...drawings].map(([owner, drawing]) => [owner, drawing.generation]),
    );
    const frame = requestAnimationFrame(() => {
      void flightOverlay.reveal(shown).catch(() => undefined);
    });
    return () => cancelAnimationFrame(frame);
  }, [drawings, region]);

  if (!region) return null;
  return (
    <div className="flight-overlay" aria-hidden>
      {[...drawings].map(([owner, drawing]) => (
        <WindowFlights
          key={owner}
          owner={owner}
          drawing={drawing}
          region={region}
          scale={scale}
          follows={follows}
        />
      ))}
    </div>
  );
}

/** One window's flights, in its coordinates, laid over where its content is on screen. */
function WindowFlights({
  owner,
  drawing,
  region,
  scale,
  follows,
}: {
  owner: string;
  drawing: OverlayDrawing;
  region: ScreenRegion;
  scale: number;
  follows: RefObject<Follows>;
}) {
  const { left, top, scale: windowScale } = drawing.window;
  const transform =
    `translate(${(left - region.left) / scale}px, ${(top - region.top) / scale}px) ` +
    `scale(${windowScale / scale})`;
  return (
    <div className="flight-overlay-window" style={{ transform }}>
      {drawing.flights.map(({ drawing: flight }) => (
        <OverlayFlight key={flight.id} owner={owner} flight={flight} follows={follows} />
      ))}
    </div>
  );
}

const OverlayFlight = memo(function OverlayFlight({
  owner,
  flight,
  follows,
}: {
  owner: string;
  flight: FlightDrawing;
  follows: RefObject<Follows>;
}) {
  const parts = useRef<FlightParts>(emptyParts());
  const onPart = useCallback(
    (key: PartKey, element: HTMLDivElement | null) => setPart(parts.current, key, element),
    [],
  );
  useLayoutEffect(() => {
    let frame = 0;
    const step = () => {
      const elapsed = flightClock() - flight.startedAt;
      const shifts = follows.current.get(owner)?.get(flight.id) ?? STILL;
      placeParts(parts.current, flight, elapsed, shifts);
      if (elapsed < flight.total) frame = requestAnimationFrame(step);
    };
    step();
    return () => cancelAnimationFrame(frame);
  }, [owner, flight, follows]);
  return <FlightBody flight={flight} onPart={onPart} />;
});
