import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { App } from "./App";
import { DragPreview } from "./components/DragPreview";
import { FlightOverlay } from "./components/FlightOverlay";
import { DRAG_PREVIEW_WINDOW, FLIGHT_OVERLAY_WINDOW } from "./lib/ipc";
import { applyRememberedLanguage } from "./i18n";
import { followLanguageSetting } from "./state/languageSetting";
import { applyRememberedTheme } from "./state/themeStore";
import "./styles/tokens.css";
import "./styles/app.css";

// Windows open hidden until the first render; this makes that render match the app's look.
applyRememberedTheme();
applyRememberedLanguage();
followLanguageSetting();

/** The window's page: Poros itself, or one of the windows it shows over the desktop. */
function pageOf(label: string) {
  if (label === DRAG_PREVIEW_WINDOW) return <DragPreview />;
  if (label === FLIGHT_OVERLAY_WINDOW) return <FlightOverlay />;
  return <App />;
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>{pageOf(getCurrentWindow().label)}</StrictMode>,
);
