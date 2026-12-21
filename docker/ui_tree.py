#!/usr/bin/env python3
"""Inspect GTK4 / Wayland UI accessibility trees via AT-SPI2 + compositor geometry.

Works identically inside the headless Sway sandbox and inside Hyprland VMs,
mapping window-relative AT-SPI2 extents into screen pixel coordinates.
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from typing import Any
import warnings

warnings.filterwarnings("ignore", category=DeprecationWarning)

INTERACTIVE_ROLES = {
    "push button",
    "toggle button",
    "check box",
    "radio button",
    "switch",
    "text",
    "password text",
    "entry",
    "search box",
    "combo box",
    "menu item",
    "check menu item",
    "radio menu item",
    "list item",
    "page tab",
    "slider",
    "spin button",
    "link",
    "table cell",
    "tree item",
    "label",
    "heading",
    "dialog",
    "frame",
    "window",
}

MEANINGFUL_STATES = {
    "active",
    "checked",
    "editable",
    "expandable",
    "expanded",
    "focusable",
    "focused",
    "pressed",
    "selected",
    "sensitive",
    "showing",
}


def _compositor_windows() -> tuple[dict[int, list[dict[str, Any]]], list[dict[str, Any]]]:
    """Query Sway or Hyprland for window screen origins keyed by PID."""
    by_pid: dict[int, list[dict[str, Any]]] = {}
    all_wins: list[dict[str, Any]] = []

    if os.environ.get("SWAYSOCK"):
        p = subprocess.run(["swaymsg", "-t", "get_tree"], capture_output=True, text=True)
        if p.returncode == 0 and p.stdout.strip():
            try:
                tree = json.loads(p.stdout)
            except Exception:
                tree = {}

            def walk(node: Any) -> None:
                if not isinstance(node, dict):
                    return
                if node.get("type") in ("con", "floating_con") and (node.get("app_id") or node.get("pid")):
                    rect = node.get("rect") or {}
                    entry = {
                        "pid": node.get("pid"),
                        "title": node.get("name") or "",
                        "app_id": node.get("app_id") or "",
                        "x": int(rect.get("x", 0)),
                        "y": int(rect.get("y", 0)),
                        "w": int(rect.get("width", 0)),
                        "h": int(rect.get("height", 0)),
                    }
                    all_wins.append(entry)
                    if isinstance(entry["pid"], int):
                        by_pid.setdefault(entry["pid"], []).append(entry)
                for child in (node.get("nodes") or []) + (node.get("floating_nodes") or []):
                    walk(child)

            walk(tree)
        return by_pid, all_wins

    if os.environ.get("HYPRLAND_INSTANCE_SIGNATURE"):
        p = subprocess.run(["hyprctl", "-j", "clients"], capture_output=True, text=True)
        if p.returncode == 0 and p.stdout.strip():
            try:
                clients = json.loads(p.stdout)
            except Exception:
                clients = []
            for c in clients if isinstance(clients, list) else []:
                at = c.get("at") or [0, 0]
                size = c.get("size") or [0, 0]
                entry = {
                    "pid": c.get("pid"),
                    "title": c.get("title") or "",
                    "app_id": c.get("class") or "",
                    "x": int(at[0]),
                    "y": int(at[1]),
                    "w": int(size[0]),
                    "h": int(size[1]),
                }
                all_wins.append(entry)
                if isinstance(entry["pid"], int):
                    by_pid.setdefault(entry["pid"], []).append(entry)

    return by_pid, all_wins


def _match_window_origin(
    pid: int | None,
    win_title: str,
    app_name: str,
    by_pid: dict[int, list[dict[str, Any]]],
    all_wins: list[dict[str, Any]],
) -> tuple[int, int, int, int]:
    candidates = by_pid.get(pid, []) if pid is not None else []
    if len(candidates) == 1:
        c = candidates[0]
        return c["x"], c["y"], c["w"], c["h"]
    for c in candidates:
        if win_title and c["title"] == win_title:
            return c["x"], c["y"], c["w"], c["h"]
    if candidates:
        c = candidates[0]
        return c["x"], c["y"], c["w"], c["h"]
    low_title = win_title.casefold()
    low_app = app_name.casefold()
    for c in all_wins:
        if low_title and c["title"].casefold() == low_title:
            return c["x"], c["y"], c["w"], c["h"]
    for c in all_wins:
        if low_app and (low_app in c["app_id"].casefold() or low_app in c["title"].casefold()):
            return c["x"], c["y"], c["w"], c["h"]
    return 0, 0, 0, 0


def _read_states(acc: Any) -> list[str]:
    try:
        st_set = acc.get_state_set()
        if not st_set:
            return []
        raw = [s.value_nick for s in st_set.get_states()]
        return sorted(s for s in raw if s in MEANINGFUL_STATES)
    except Exception:
        return []


def _read_text(acc: Any) -> str:
    try:
        tif = acc.get_text_iface()
        if not tif:
            return ""
        n = tif.get_character_count()
        if n <= 0:
            return ""
        return (tif.get_text(0, min(n, 240)) or "").strip()
    except Exception:
        return ""


def _read_value(acc: Any) -> dict[str, float] | None:
    try:
        vif = acc.get_value_iface()
        if not vif:
            return None
        return {
            "current": round(float(vif.get_current_value()), 4),
            "min": round(float(vif.get_minimum_value()), 4),
            "max": round(float(vif.get_maximum_value()), 4),
        }
    except Exception:
        return None


NOISY_LABEL_ACTIONS = {
    "clipboard.copy",
    "clipboard.cut",
    "clipboard.paste",
    "selection.delete",
    "selection.select-all",
    "link.open",
    "link.copy",
    "menu.popup",
}

CONTAINER_LABEL_ROLES = {
    "push button",
    "toggle button",
    "check box",
    "radio button",
    "list item",
    "menu item",
    "page tab",
}


def _read_actions(acc: Any, role: str = "") -> list[str]:
    try:
        aif = acc.get_action_iface()
        if not aif:
            return []
        count = aif.get_n_actions()
        names = []
        for idx in range(min(count, 8)):
            nm = aif.get_action_name(idx)
            if not nm:
                continue
            if role == "label" and nm in NOISY_LABEL_ACTIONS:
                continue
            names.append(nm)
        return names
    except Exception:
        return []


def _infer_label_from_descendants(acc: Any, max_depth: int = 3) -> str:
    """For GTK4 buttons/rows whose accessible name is empty, collect visible child label text."""
    if max_depth <= 0 or acc is None:
        return ""
    parts: list[str] = []
    try:
        count = min(acc.get_child_count(), 12)
    except Exception:
        return ""
    for idx in range(count):
        try:
            child = acc.get_child_at_index(idx)
            if child is None:
                continue
            cname = (child.get_name() or "").strip()
            crole = child.get_role_name() or ""
            if crole == "label" and cname:
                parts.append(cname)
            elif not cname and max_depth > 1:
                sub = _infer_label_from_descendants(child, max_depth - 1)
                if sub:
                    parts.append(sub)
        except Exception:
            continue
    return " ".join(parts).strip()


def main() -> int:
    parser = argparse.ArgumentParser(description="Inspect AT-SPI2 UI accessibility tree as JSON")
    parser.add_argument("--query", default="", help="Case-insensitive substring filter on name/text/description")
    parser.add_argument("--role", default="", help="Case-insensitive substring filter on role")
    parser.add_argument("--app", default="", help="Case-insensitive substring filter on app or window name")
    parser.add_argument("--all", action="store_true", help="Include layout containers and invisible nodes")
    parser.add_argument("--max-nodes", type=int, default=250, help="Maximum widgets to return")
    parser.add_argument("--activate", action="store_true", help="Invoke default AT-SPI action on first matching node")
    args = parser.parse_args()

    try:
        import gi

        gi.require_version("Atspi", "2.0")
        from gi.repository import Atspi
    except Exception as exc:
        print(json.dumps({"error": f"AT-SPI2 Python bindings unavailable: {exc}", "nodes": []}))
        return 1

    by_pid, all_wins = _compositor_windows()
    desktop = Atspi.get_desktop(0)
    if desktop is None:
        print(json.dumps({"error": "AT-SPI2 desktop unavailable", "nodes": []}))
        return 1

    query_low = args.query.strip().casefold()
    role_low = args.role.strip().casefold()
    app_low = args.app.strip().casefold()

    apps_summary: list[dict[str, Any]] = []
    nodes: list[dict[str, Any]] = []
    matched_handles: list[tuple[dict[str, Any], Any]] = []
    truncated = False

    for app_idx in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(app_idx)
        if app is None:
            continue
        try:
            app_name = app.get_name() or ""
            pid = app.get_process_id()
        except Exception:
            continue

        if app_low and app_low not in app_name.casefold():
            # Also check window titles below before skipping completely.
            win_match = False
            for wi in range(app.get_child_count()):
                w = app.get_child_at_index(wi)
                if w and app_low in (w.get_name() or "").casefold():
                    win_match = True
                    break
            if not win_match:
                continue

        apps_summary.append({"name": app_name, "pid": pid, "windows": app.get_child_count()})

        for win_idx in range(app.get_child_count()):
            win = app.get_child_at_index(win_idx)
            if win is None:
                continue
            try:
                win_title = win.get_name() or ""
            except Exception:
                win_title = ""
            wx, wy, ww, wh = _match_window_origin(pid, win_title, app_name, by_pid, all_wins)

            # Compensate for any GTK client-side shadow margin when AT-SPI window
            # size exceeds compositor geometry.
            csd_dx = 0
            csd_dy = 0
            try:
                wcomp = win.get_component_iface()
                if wcomp and ww > 0 and wh > 0:
                    wext = wcomp.get_extents(Atspi.CoordType.WINDOW)
                    if wext.width > ww:
                        csd_dx = -(wext.width - ww) // 2
                    if wext.height > wh:
                        csd_dy = -(wext.height - wh) // 2
            except Exception:
                pass

            def visit(acc: Any, depth: int) -> None:
                nonlocal truncated
                if len(nodes) >= args.max_nodes:
                    truncated = True
                    return
                if depth > 28 or acc is None:
                    return
                try:
                    role = acc.get_role_name() or ""
                    name = (acc.get_name() or "").strip()
                    desc = (acc.get_description() or "").strip()
                    states = _read_states(acc)
                except Exception:
                    return

                showing = "showing" in states
                if not args.all and not showing and depth > 0:
                    return

                if not name and role in CONTAINER_LABEL_ROLES:
                    name = _infer_label_from_descendants(acc)

                text = _read_text(acc)
                actions = _read_actions(acc, role)
                value = _read_value(acc) if role in ("slider", "spin button", "progress bar") else None

                rect: list[int] | None = None
                center: list[int] | None = None
                try:
                    comp = acc.get_component_iface()
                    if comp:
                        ext = comp.get_extents(Atspi.CoordType.WINDOW)
                        if ext.width > 0 and ext.height > 0:
                            sx = wx + ext.x + csd_dx
                            sy = wy + ext.y + csd_dy
                            rect = [sx, sy, int(ext.width), int(ext.height)]
                            center = [sx + int(ext.width) // 2, sy + int(ext.height) // 2]
                except Exception:
                    pass

                is_interesting = args.all or (
                    role in INTERACTIVE_ROLES
                    and (bool(name) or bool(text) or bool(desc) or bool(actions) or value is not None)
                )

                if is_interesting:
                    haystack = f"{name}\n{text}\n{desc}".casefold()
                    query_ok = (not query_low) or (query_low in haystack)
                    role_ok = (not role_low) or (role_low in role.casefold())
                    if query_ok and role_ok:
                        item: dict[str, Any] = {
                            "app": app_name,
                            "window": win_title,
                            "role": role,
                            "name": name,
                        }
                        if text and text != name:
                            item["text"] = text
                        if desc:
                            item["description"] = desc
                        if value is not None:
                            item["value"] = value
                        if states:
                            item["states"] = states
                        if actions:
                            item["actions"] = actions
                        if rect is not None:
                            item["rect"] = rect
                            item["center"] = center
                        nodes.append(item)
                        matched_handles.append((item, acc))

                try:
                    n_children = acc.get_child_count()
                except Exception:
                    n_children = 0
                for idx in range(min(n_children, 200)):
                    if len(nodes) >= args.max_nodes:
                        truncated = True
                        return
                    try:
                        child = acc.get_child_at_index(idx)
                    except Exception:
                        continue
                    visit(child, depth + 1)

            visit(win, 0)

    activated = None
    if args.activate and matched_handles:
        # Prefer actionable interactive controls over static labels when activating.
        chosen = next(
            (pair for pair in matched_handles if pair[0].get("actions")),
            matched_handles[0],
        )
        try:
            aif = chosen[1].get_action_iface()
            if aif and aif.get_n_actions() > 0:
                ok = bool(aif.do_action(0))
                activated = {"ok": ok, "action": aif.get_action_name(0), "node": chosen[0]}
            else:
                activated = {"ok": False, "error": "matched widget exposes no AT-SPI actions", "node": chosen[0]}
        except Exception as exc:
            activated = {"ok": False, "error": str(exc), "node": chosen[0]}

    out: dict[str, Any] = {
        "apps": apps_summary,
        "count": len(nodes),
        "truncated": truncated,
        "nodes": nodes,
    }
    if activated is not None:
        out["activated"] = activated
    print(json.dumps(out))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
