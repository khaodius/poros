import { useEffect, type RefObject } from "react";
import { WHEEL_STEP_MIN, glideAt, nextGlide, wheelDistance, type Glide } from "../lib/smoothScroll";

interface SidewaysWheelOptions {
  /** Off while the elements are not on the page. */
  enabled: boolean;
  /** Steps of the wheel glide, as the smooth scrolling setting has lists do. */
  smooth: boolean;
}

/**
 * The mouse wheel over `area` scrolls `scroller` sideways: down or right moves on toward its
 * end, up or left back toward its start. It takes the wheel only while there is somewhere to go.
 */
export function useSidewaysWheel(
  area: RefObject<HTMLElement | null>,
  scroller: RefObject<HTMLElement | null>,
  { enabled, smooth }: SidewaysWheelOptions,
) {
  useEffect(() => {
    const target = area.current;
    const element = scroller.current;
    if (!enabled || !target || !element) return;
    let glide: (Glide & { placed: number }) | null = null;
    let frame = 0;

    const step = (now: number) => {
      // Something else scrolled it, such as a new path showing its end.
      if (!glide || Math.abs(element.scrollLeft - glide.placed) > 1) {
        glide = null;
        frame = 0;
        return;
      }
      const { position, done } = glideAt(glide, now);
      element.scrollLeft = position;
      glide.placed = element.scrollLeft;
      if (done) glide = null;
      frame = glide ? requestAnimationFrame(step) : 0;
    };

    const handleWheel = (event: WheelEvent) => {
      // Ctrl with the wheel changes the text size.
      if (event.ctrlKey) return;
      const limit = element.scrollWidth - element.clientWidth;
      if (limit <= 0) return;
      const sideways = Math.abs(event.deltaX) > Math.abs(event.deltaY);
      const distance = wheelDistance(
        { deltaY: sideways ? event.deltaX : event.deltaY, deltaMode: event.deltaMode },
        element.clientWidth,
      );
      if (distance === 0) return;
      event.preventDefault();
      const position = element.scrollLeft;
      if (!smooth || Math.abs(distance) < WHEEL_STEP_MIN) {
        glide = null;
        element.scrollLeft = position + distance;
        return;
      }
      glide = {
        ...nextGlide(glide ?? undefined, position, distance, limit, performance.now()),
        placed: position,
      };
      if (!frame) frame = requestAnimationFrame(step);
    };

    target.addEventListener("wheel", handleWheel, { passive: false });
    return () => {
      target.removeEventListener("wheel", handleWheel);
      cancelAnimationFrame(frame);
    };
  }, [area, scroller, enabled, smooth]);
}
