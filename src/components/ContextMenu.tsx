import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type ReactNode,
  type RefObject,
} from "react";
import { Check, ChevronRight } from "lucide-react";
import { rememberFocus } from "../lib/focus";
import { insetBounds, placeMenuAt, placeSubmenu, type MenuPlacement } from "../lib/menuPlacement";
import { visibleBounds } from "../lib/visibleArea";

interface MenuAction {
  label: string;
  icon?: ReactNode;
  shortcut?: string;
  disabled?: boolean;
  danger?: boolean;
  /** Makes the item a checkbox showing this state. */
  checked?: boolean;
  onSelect: () => void;
}

interface MenuSubmenu {
  label: string;
  icon?: ReactNode;
  disabled?: boolean;
  items: MenuItem[];
}

export type MenuItem = MenuAction | MenuSubmenu | "separator";

interface ContextMenuProps {
  x: number;
  y: number;
  items: MenuItem[];
  onClose: () => void;
}

const EDGE_MARGIN = 4;
const LEVEL_ITEMS =
  ":scope > .context-menu-item:not(:disabled), :scope > .context-menu-entry > .context-menu-item:not(:disabled)";

function levelButtons(panel: HTMLElement | null): HTMLButtonElement[] {
  return Array.from(panel?.querySelectorAll<HTMLButtonElement>(LEVEL_ITEMS) ?? []);
}

/** Where a menu is measured before it is placed: at the window's corner, where nothing squeezes it. */
const UNPLACED: MenuPlacement = { left: 0, top: 0 };

export function ContextMenu({ x, y, items, onClose }: ContextMenuProps) {
  const menuRef = useRef<HTMLDivElement>(null);
  const anchor = `${x},${y}`;
  const [placed, setPlaced] = useState<{ anchor: string; placement: MenuPlacement } | null>(null);
  const placement = placed?.anchor === anchor ? placed.placement : UNPLACED;

  // Noted as the menu first renders, before it focuses its first item.
  const [returnFocus] = useState(rememberFocus);

  useEffect(() => {
    const menu = menuRef.current;
    return () => returnFocus(menu);
  }, [returnFocus]);

  // Kept to the part of the window the screen shows, which can end before the window does.
  useLayoutEffect(() => {
    const menu = menuRef.current;
    if (!menu) return;
    const { width, height } = menu.getBoundingClientRect();
    const bounds = insetBounds(visibleBounds({ x, y }), EDGE_MARGIN);
    setPlaced({ anchor: `${x},${y}`, placement: placeMenuAt({ x, y }, { width, height }, bounds) });
    levelButtons(menu)[0]?.focus();
  }, [x, y]);

  useEffect(() => {
    const closeOnOutside = (event: MouseEvent) => {
      if (!menuRef.current?.contains(event.target as Node)) onClose();
    };
    const closeOnKey = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("mousedown", closeOnOutside, true);
    window.addEventListener("keydown", closeOnKey, true);
    window.addEventListener("blur", onClose);
    window.addEventListener("resize", onClose);
    return () => {
      window.removeEventListener("mousedown", closeOnOutside, true);
      window.removeEventListener("keydown", closeOnKey, true);
      window.removeEventListener("blur", onClose);
      window.removeEventListener("resize", onClose);
    };
  }, [onClose]);

  return (
    <MenuPanel
      panelRef={menuRef}
      className="context-menu"
      style={placement}
      items={items}
      onClose={onClose}
    />
  );
}

interface MenuPanelProps {
  panelRef: RefObject<HTMLDivElement | null>;
  className: string;
  style?: CSSProperties;
  items: MenuItem[];
  onClose: () => void;
  /** For a submenu: closes it and returns focus to the item that opened it. */
  onLeave?: () => void;
}

function MenuPanel({ panelRef, className, style, items, onClose, onLeave }: MenuPanelProps) {
  const [openSubmenu, setOpenSubmenu] = useState<{ label: string; focus: boolean } | null>(null);

  const moveFocus = (step: number) => {
    const buttons = levelButtons(panelRef.current);
    const current = buttons.indexOf(document.activeElement as HTMLButtonElement);
    buttons[(current + step + buttons.length) % buttons.length]?.focus();
  };

  const handleKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const focusedSubmenu = (event.target as HTMLElement).dataset.submenu;
    if (event.key === "ArrowDown") moveFocus(1);
    else if (event.key === "ArrowUp") moveFocus(-1);
    else if (event.key === "ArrowRight" && focusedSubmenu) {
      setOpenSubmenu({ label: focusedSubmenu, focus: true });
    } else if (event.key === "ArrowLeft" && onLeave) onLeave();
    else return;
    event.preventDefault();
    event.stopPropagation();
  };

  return (
    <div
      ref={panelRef}
      className={className}
      role="menu"
      style={style}
      onContextMenu={(event) => event.preventDefault()}
      onKeyDown={handleKeyDown}
    >
      {items.map((item, index) => {
        if (item === "separator") {
          return <div key={`separator-${index}`} className="context-menu-separator" />;
        }
        if ("items" in item) {
          const open = openSubmenu?.label === item.label;
          return (
            <div
              key={item.label}
              className="context-menu-entry"
              onMouseEnter={() =>
                !item.disabled && setOpenSubmenu({ label: item.label, focus: false })
              }
            >
              <button
                type="button"
                role="menuitem"
                aria-haspopup="menu"
                aria-expanded={open}
                className={`context-menu-item ${open ? "is-open" : ""}`}
                disabled={item.disabled}
                data-submenu={item.label}
                onClick={() => setOpenSubmenu(open ? null : { label: item.label, focus: true })}
              >
                <span className="context-menu-icon">{item.icon}</span>
                <span className="context-menu-label">{item.label}</span>
                <ChevronRight size={14} className="context-menu-arrow" />
              </button>
              {open && (
                <Submenu
                  items={item.items}
                  focusFirst={openSubmenu.focus}
                  onClose={onClose}
                  onLeave={() => {
                    setOpenSubmenu(null);
                    levelButtons(panelRef.current)
                      .find((button) => button.dataset.submenu === item.label)
                      ?.focus();
                  }}
                />
              )}
            </div>
          );
        }
        return (
          <button
            key={item.label}
            type="button"
            role={item.checked === undefined ? "menuitem" : "menuitemcheckbox"}
            aria-checked={item.checked}
            className={`context-menu-item ${item.danger ? "danger" : ""}`}
            disabled={item.disabled}
            onMouseEnter={() => setOpenSubmenu(null)}
            onClick={() => {
              onClose();
              item.onSelect();
            }}
          >
            <span className="context-menu-icon">
              {item.checked ? <Check size={14} /> : item.icon}
            </span>
            <span className="context-menu-label">{item.label}</span>
            {item.shortcut && <kbd>{item.shortcut}</kbd>}
          </button>
        );
      })}
    </div>
  );
}

interface SubmenuProps {
  items: MenuItem[];
  focusFirst: boolean;
  onClose: () => void;
  onLeave: () => void;
}

/**
 * Opens beside its item, on the left when there is no room on the right. It is placed on the
 * window rather than in its menu, which would cut it off when the menu scrolls.
 */
function Submenu({ items, focusFirst, onClose, onLeave }: SubmenuProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  const [placement, setPlacement] = useState<MenuPlacement>(UNPLACED);

  useLayoutEffect(() => {
    const panel = panelRef.current;
    const entry = panel?.parentElement;
    if (!panel || !entry) return;
    const size = panel.getBoundingClientRect();
    const place = () => {
      const item = entry.getBoundingClientRect();
      const middle = { x: (item.left + item.right) / 2, y: (item.top + item.bottom) / 2 };
      setPlacement(placeSubmenu(item, size, insetBounds(visibleBounds(middle), EDGE_MARGIN)));
    };
    place();
    const menu = entry.parentElement;
    menu?.addEventListener("scroll", place);
    return () => menu?.removeEventListener("scroll", place);
  }, []);

  useLayoutEffect(() => {
    if (focusFirst) levelButtons(panelRef.current)[0]?.focus();
  }, [focusFirst]);

  return (
    <MenuPanel
      panelRef={panelRef}
      className="context-menu is-submenu"
      style={placement}
      items={items}
      onClose={onClose}
      onLeave={onLeave}
    />
  );
}
