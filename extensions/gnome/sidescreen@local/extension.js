// Sidescreen window control.
//
// GNOME on Wayland does not let ordinary programs list or move other programs'
// windows, so the Sidescreen host asks this extension to do it. The API is on the
// session bus as org.sidescreen.Shell at /org/sidescreen/Windows. Only your own
// user session can reach it.

import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const API_VERSION = 1;

const IFACE = `
<node>
  <interface name="org.sidescreen.Windows">
    <method name="Version">
      <arg type="u" direction="out" name="version"/>
    </method>
    <method name="ListWindows">
      <arg type="s" direction="out" name="json"/>
    </method>
    <method name="MoveToPoint">
      <arg type="t" direction="in" name="id"/>
      <arg type="i" direction="in" name="x"/>
      <arg type="i" direction="in" name="y"/>
      <arg type="b" direction="in" name="fill"/>
      <arg type="b" direction="out" name="ok"/>
    </method>
    <method name="Activate">
      <arg type="t" direction="in" name="id"/>
      <arg type="b" direction="out" name="ok"/>
    </method>
  </interface>
</node>`;

export default class SidescreenExtension extends Extension {
    enable() {
        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._dbus.export(Gio.DBus.session, '/org/sidescreen/Windows');
        this._owner = Gio.bus_own_name_on_connection(
            Gio.DBus.session, 'org.sidescreen.Shell', Gio.BusNameOwnerFlags.NONE, null, null);
    }

    disable() {
        if (this._owner) Gio.bus_unown_name(this._owner);
        this._owner = 0;
        this._dbus?.unexport();
        this._dbus = null;
    }

    // ---- helpers -------------------------------------------------------------

    _windows() {
        return global.get_window_actors()
            .map(a => a.meta_window)
            .filter(w => w && w.get_window_type() === Meta.WindowType.NORMAL && !w.is_skip_taskbar());
    }

    _find(id) {
        return this._windows().find(w => w.get_id() === Number(id)) ?? null;
    }

    // Index of the monitor that really contains (x, y), or -1. Mutter's own lookup
    // falls back to the nearest monitor, which would send a window to the wrong screen.
    _monitorAt(x, y) {
        const n = global.display.get_n_monitors();
        for (let i = 0; i < n; i++) {
            const g = global.display.get_monitor_geometry(i);
            if (x >= g.x && x < g.x + g.width && y >= g.y && y < g.y + g.height) return i;
        }
        return -1;
    }

    // ---- D-Bus methods -------------------------------------------------------

    Version() {
        return API_VERSION;
    }

    ListWindows() {
        const tracker = Shell.WindowTracker.get_default();
        const list = this._windows().map(w => {
            const r = w.get_frame_rect();
            const app = tracker.get_window_app(w);
            return {
                id: w.get_id(),
                title: w.get_title() ?? '',
                app: app?.get_name() ?? w.get_wm_class() ?? '',
                app_id: app?.get_id() ?? '',
                // The monitor the window mostly sits on, as the origin of that monitor.
                monitor: global.display.get_monitor_geometry(w.get_monitor()),
                x: r.x, y: r.y, width: r.width, height: r.height,
                minimized: w.minimized,
            };
        }).map(w => ({
            ...w,
            monitor: {x: w.monitor.x, y: w.monitor.y, width: w.monitor.width, height: w.monitor.height},
        }));
        return JSON.stringify(list);
    }

    // Move a window onto the monitor that contains the point (x, y). With `fill`
    // the window is maximised there, which suits a phone or tablet screen.
    MoveToPoint(id, x, y, fill) {
        const win = this._find(id);
        if (!win) return false;
        const target = this._monitorAt(x, y);
        if (target < 0) return false;

        if (win.is_fullscreen()) win.unmake_fullscreen();
        if (win.minimized) win.unminimize();
        // A maximised window will not move to another monitor, so un-maximise first.
        win.unmaximize();

        if (win.get_monitor() !== target) win.move_to_monitor(target);
        if (fill) win.maximize();
        win.activate(global.get_current_time());
        return true;
    }

    Activate(id) {
        const win = this._find(id);
        if (!win) return false;
        if (win.minimized) win.unminimize();
        win.activate(global.get_current_time());
        return true;
    }
}
