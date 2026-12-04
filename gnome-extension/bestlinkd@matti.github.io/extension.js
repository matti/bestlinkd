import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const POLL_INTERVAL_SEC = 1;

function getSocketPath() {
    const runtimeDir = GLib.get_user_runtime_dir();
    if (runtimeDir)
        return GLib.build_filenamev([runtimeDir, 'bestlinkd.sock']);
    return `/tmp/bestlinkd-${GLib.get_user_name()}.sock`;
}

function queryDaemonAsync(command, cancellable, callback) {
    const socketPath = getSocketPath();
    const address = Gio.UnixSocketAddress.new(socketPath);
    const client = new Gio.SocketClient();
    client.set_timeout(2);

    client.connect_async(address, cancellable, (src, res) => {
        let conn;
        try {
            conn = src.connect_finish(res);
        } catch (err) {
            callback(err, null);
            return;
        }

        const outStream = conn.get_output_stream();
        const bytes = new GLib.Bytes(new TextEncoder().encode(`${command}\n`));

        outStream.write_bytes_async(bytes, GLib.PRIORITY_DEFAULT, cancellable, (osrc, ores) => {
            try {
                osrc.write_bytes_finish(ores);
            } catch (err) {
                conn.close_async(GLib.PRIORITY_DEFAULT, null, null);
                callback(err, null);
                return;
            }

            const dataIn = new Gio.DataInputStream({
                base_stream: conn.get_input_stream(),
            });

            dataIn.read_line_async(GLib.PRIORITY_DEFAULT, cancellable, (isrc, ires) => {
                let line = null;
                let readErr = null;
                try {
                    const [raw] = isrc.read_line_finish_utf8(ires);
                    line = raw;
                } catch (err) {
                    readErr = err;
                }
                conn.close_async(GLib.PRIORITY_DEFAULT, null, null);
                callback(readErr, line);
            });
        });
    });
}

function formatProbeSummary(probe) {
    if (!probe)
        return 'idle';
    const rtt = probe.median_rtt_ms !== null && probe.median_rtt_ms !== undefined
        ? `${Math.round(probe.median_rtt_ms)}ms`
        : 'timeout';
    const parts = [rtt, `${Math.round(probe.loss_pct)}% loss`];
    if (probe.http && probe.http !== 'ok' && probe.http !== 'skipped')
        parts.push(`http:${probe.http}`);
    if (probe.rssi_dbm !== null && probe.rssi_dbm !== undefined)
        parts.push(`${probe.rssi_dbm}dBm`);
    return parts.join(', ');
}

class BestlinkIndicator {
    constructor() {
        this.button = new PanelMenu.Button(0.0, 'bestlinkd', false);
        this.menu = this.button.menu;

        this._cancellable = new Gio.Cancellable();
        this._timerId = null;

        const box = new St.BoxLayout({
            style_class: 'panel-status-menu-box bestlinkd-box',
        });

        this._icon = new St.Icon({
            icon_name: 'network-wireless-symbolic',
            style_class: 'system-status-icon bestlinkd-icon',
        });

        this._label = new St.Label({
            text: '',
            y_align: Clutter.ActorAlign.CENTER,
            style_class: 'bestlinkd-label',
        });

        box.add_child(this._icon);
        box.add_child(this._label);
        this.button.add_child(box);

        // Status section (non-reactive info rows)
        this._headerItem = new PopupMenu.PopupMenuItem('bestlinkd: connecting...', {
            reactive: false,
            can_focus: false,
        });
        this._headerItem.label.add_style_class_name('bestlinkd-header');
        this.menu.addMenuItem(this._headerItem);

        this._reasonItem = new PopupMenu.PopupMenuItem('', {
            reactive: false,
            can_focus: false,
        });
        this._reasonItem.label.add_style_class_name('bestlinkd-detail');
        this.menu.addMenuItem(this._reasonItem);

        this._wifiItem = new PopupMenu.PopupMenuItem('Wi-Fi: --', {
            reactive: false,
            can_focus: false,
        });
        this._wifiItem.label.add_style_class_name('bestlinkd-detail');
        this.menu.addMenuItem(this._wifiItem);

        this._wwanItem = new PopupMenu.PopupMenuItem('5G: --', {
            reactive: false,
            can_focus: false,
        });
        this._wwanItem.label.add_style_class_name('bestlinkd-detail');
        this.menu.addMenuItem(this._wwanItem);

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        // Mode switcher items
        this._modeItems = {
            auto: new PopupMenu.PopupMenuItem('Auto (quality-based)'),
            wifi: new PopupMenu.PopupMenuItem('Prefer Wi-Fi'),
            wwan: new PopupMenu.PopupMenuItem('Prefer 5G / WWAN'),
        };

        for (const [mode, item] of Object.entries(this._modeItems)) {
            item.connect('activate', () => this._setMode(mode));
            this.menu.addMenuItem(item);
        }

        this.menu.connect('open-state-changed', (_menu, isOpen) => {
            if (isOpen)
                this._refresh();
        });

        this._refresh();
        this._timerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, POLL_INTERVAL_SEC, () => {
            this._refresh();
            return GLib.SOURCE_CONTINUE;
        });
    }

    _setMode(mode) {
        queryDaemonAsync(`mode ${mode}`, this._cancellable, () => {
            GLib.timeout_add(GLib.PRIORITY_DEFAULT, 250, () => {
                if (!this._cancellable.is_cancelled())
                    this._refresh();
                return GLib.SOURCE_REMOVE;
            });
        });
    }

    _refresh() {
        queryDaemonAsync('status-json', this._cancellable, (err, line) => {
            if (this._cancellable.is_cancelled())
                return;
            if (err || !line) {
                this._renderOffline();
                return;
            }
            try {
                const st = JSON.parse(line);
                this._renderStatus(st);
            } catch (_parseErr) {
                this._renderOffline();
            }
        });
    }

    _renderOffline() {
        this._icon.icon_name = 'network-offline-symbolic';
        this._label.text = '';
        this._label.visible = false;
        this._label.remove_style_class_name('bestlinkd-label-wwan');
        this._label.remove_style_class_name('bestlinkd-label-4g');
        this._label.add_style_class_name('bestlinkd-label-offline');

        this._headerItem.label.text = 'bestlinkd daemon not running';
        this._reasonItem.label.text = 'Start with: systemctl --user start bestlinkd';
        this._wifiItem.label.text = 'Wi-Fi: --';
        this._wwanItem.label.text = 'WWAN: --';
        for (const item of Object.values(this._modeItems))
            item.setOrnament(PopupMenu.Ornament.NONE);
    }

    _renderStatus(st) {
        this._label.remove_style_class_name('bestlinkd-label-offline');
        this._label.remove_style_class_name('bestlinkd-label-wwan');
        this._label.remove_style_class_name('bestlinkd-label-4g');

        const pinned = st.mode && st.mode !== 'auto' ? '*' : '';

        if (st.active === 'wifi') {
            this._icon.icon_name = 'network-wireless-symbolic';
            const rtt = st.wifi?.probe?.median_rtt_ms;
            if (rtt !== null && rtt !== undefined) {
                this._label.text = `${Math.round(rtt)}ms${pinned}`;
                this._label.visible = true;
            } else if (pinned) {
                this._label.text = pinned;
                this._label.visible = true;
            } else {
                this._label.text = '';
                this._label.visible = false;
            }
        } else if (st.active === 'wwan') {
            this._icon.icon_name = 'network-cellular-signal-excellent-symbolic';
            const rtt = st.wwan?.probe?.median_rtt_ms;
            const tech = st.wwan?.tech || '';
            const is4g = tech.includes('lte') && !tech.includes('5gnr');
            const prefix = is4g ? '4G ' : '';
            this._label.add_style_class_name(is4g ? 'bestlinkd-label-4g' : 'bestlinkd-label-wwan');
            if (rtt !== null && rtt !== undefined) {
                this._label.text = `${prefix}${Math.round(rtt)}ms${pinned}`;
                this._label.visible = true;
            } else if (prefix || pinned) {
                this._label.text = `${prefix.trim()}${pinned}`;
                this._label.visible = true;
            } else {
                this._label.text = '';
                this._label.visible = false;
            }
        } else {
            this._icon.icon_name = 'network-offline-symbolic';
            this._label.add_style_class_name('bestlinkd-label-offline');
            this._label.text = '';
            this._label.visible = false;
        }

        const activeName = st.active === 'wwan' ? '5G / WWAN' : (st.active === 'wifi' ? 'Wi-Fi' : 'None');
        this._headerItem.label.text = `Active: ${activeName} (${st.mode}, ${st.switches} switches)`;
        this._reasonItem.label.text = st.reason || '';

        if (st.wifi?.connection) {
            const m = st.wifi.metric !== null && st.wifi.metric !== undefined ? `m=${st.wifi.metric}` : 'no route';
            this._wifiItem.label.text = `Wi-Fi (${st.wifi.connection}): ${formatProbeSummary(st.wifi.probe)} [${m}]`;
        } else {
            this._wifiItem.label.text = 'Wi-Fi: disconnected';
        }

        if (st.wwan?.connection) {
            const m = st.wwan.metric !== null && st.wwan.metric !== undefined ? `m=${st.wwan.metric}` : 'no route';
            const roam = st.roaming ? ', roaming' : '';
            const tech = st.wwan.tech ? `, ${st.wwan.tech}` : '';
            const tier = st.wwan.tier && st.wwan.tier !== '5g-auto' ? `, ${st.wwan.tier}` : '';
            this._wwanItem.label.text = `WWAN (${st.wwan.connection}${tech}${tier}${roam}): ${formatProbeSummary(st.wwan.probe)} [${m}]`;
        } else {
            this._wwanItem.label.text = 'WWAN: disconnected';
        }

        for (const [mode, item] of Object.entries(this._modeItems)) {
            item.setOrnament(st.mode === mode ? PopupMenu.Ornament.DOT : PopupMenu.Ornament.NONE);
        }
    }

    destroy() {
        if (this._timerId) {
            GLib.source_remove(this._timerId);
            this._timerId = null;
        }
        if (this._cancellable) {
            this._cancellable.cancel();
            this._cancellable = null;
        }
        if (this.button) {
            this.button.destroy();
            this.button = null;
        }
    }
}

export default class BestlinkdExtension extends Extension {
    enable() {
        this._indicator = new BestlinkIndicator();
        Main.panel.addToStatusArea(this.uuid, this._indicator.button, 1, 'right');
    }

    disable() {
        if (this._indicator) {
            this._indicator.destroy();
            this._indicator = null;
        }
    }
}
