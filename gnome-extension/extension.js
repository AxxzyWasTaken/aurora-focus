// Sends [[id, pid, visible], ...] over the session bus whenever that list
// changes, and does nothing in between.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const NAME = 'io.github.axxzywastaken.AuroraFocus.GnomeShell';
const PATH = '/io/github/axxzywastaken/AuroraFocus';
const XML = `<node><interface name="${NAME}">
<method name="Get"><arg name="windows" type="s" direction="out"/></method>
<signal name="Changed"><arg name="windows" type="s"/></signal>
</interface></node>`;
const WINDOW_SIGNALS = ['notify::minimized', 'notify::on-all-workspaces', 'workspace-changed'];

export default class AuroraFocus extends Extension {
    enable() {
        this._windows = new Map();
        this._last = '';
        this._created = global.display.connect('window-created', (_, w) => this._watch(w));
        this._switched = global.workspace_manager.connect(
            'active-workspace-changed', () => this._send());
        for (const actor of global.get_window_actors())
            this._watch(actor.meta_window);
        this._object = Gio.DBusExportedObject.wrapJSObject(XML, this);
        this._object.export(Gio.DBus.session, PATH);
        this._name = Gio.DBus.session.own_name(NAME, Gio.BusNameOwnerFlags.NONE, null, null);
        this._send();
    }

    disable() {
        Gio.DBus.session.unown_name(this._name);
        this._object.unexport();
        this._object = null;
        global.display.disconnect(this._created);
        global.workspace_manager.disconnect(this._switched);
        for (const [window, ids] of this._windows)
            ids.forEach(id => window.disconnect(id));
        this._windows = null;
    }

    Get() {
        return this._list();
    }

    _watch(window) {
        if (this._windows.has(window) || window.is_override_redirect())
            return;
        const ids = WINDOW_SIGNALS.map(name => window.connect(name, () => this._send()));
        ids.push(window.connect('unmanaged', () => {
            this._windows.delete(window);
            this._send();
        }));
        this._windows.set(window, ids);
        this._send();
    }

    _visible(window) {
        const workspace = window.get_workspace();
        return !window.minimized &&
            (window.is_on_all_workspaces() || !workspace || workspace.active);
    }

    _list() {
        return JSON.stringify([...this._windows.keys()].map(
            w => [w.get_id(), w.get_pid(), this._visible(w)]));
    }

    _send() {
        const list = this._list();
        if (list === this._last)
            return;
        this._last = list;
        this._object?.emit_signal('Changed', new GLib.Variant('(s)', [list]));
    }
}
