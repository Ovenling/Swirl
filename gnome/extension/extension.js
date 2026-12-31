/* SPDX-License-Identifier: MIT
 * MIT License
 *
 * Copyright (c) 2026 Yan Li
 *
 * Permission is hereby granted, free of charge, to any person obtaining a copy
 * of this software and associated documentation files (the "Software"), to deal
 * in the Software without restriction, including without limitation the rights
 * to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
 * copies of the Software, and to permit persons to whom the Software is
 * furnished to do so, subject to the following conditions:
 *
 * The above copyright notice and this permission notice shall be included in all
 * copies or substantial portions of the Software.
 *
 * THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 * IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 * FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
 * AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 * LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
 * OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
 * SOFTWARE.
 */
import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import {Extension, InjectionManager} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {Bridge} from './bridge.js';
import {PolicyError} from './policy.js';
import {WindowPolicy} from './window-policy.js';

export default class SwirlExtension extends Extension {
    enable() {
        this._owned = new Map();
        this._revoked = new WeakSet();
        this._animationWindows = new WeakSet();
        this._injections = new InjectionManager();
        const extension = this;
        this._injections.overrideMethod(Main.wm, '_shouldAnimateActor', original => function (actor, ...args) {
            if (extension._animationWindows.has(actor.get_meta_window())) return false;
            return original.call(this, actor, ...args);
        });
        this._bridge = new Bridge(Gio.DBus.session, {
            locked: () => this._locked(),
            snapshot: () => this._snapshot(),
            place: entry => this._place(entry),
            release: entries => this._release(entries),
            failed: error => {
                console.error(`Swirl bridge stopped: ${error.message}`);
                this.disable();
            },
        });
        this._createdId = global.display.connect('window-created', (_display, window) => {
            this._guard(() => this._consider(window));
        });
        this._sessionModeId = Main.sessionMode.connect('updated', () => this._guard(() => this._syncLock()));
        this._screenLockId = Main.screenShield?.connect('locked-changed', () => this._guard(() => this._syncLock())) ?? 0;
        this._bridge.start().catch(error => {
            console.error(`Swirl bridge could not start: ${error.message}`);
            this.disable();
        });
    }

    disable() {
        if (this._screenLockId) Main.screenShield.disconnect(this._screenLockId);
        if (this._sessionModeId) Main.sessionMode.disconnect(this._sessionModeId);
        if (this._createdId) global.display.disconnect(this._createdId);
        this._screenLockId = this._sessionModeId = this._createdId = 0;
        try { this._bridge?.stop(); }
        catch (error) { console.error(`Swirl bridge cleanup failed: ${error.message}`); }
        this._bridge = null;
        for (const window of [...this._owned?.keys() ?? []]) {
            try { this._hide(window); }
            catch (error) { console.error(`Swirl could not hide a window: ${error.message}`); }
        }
        this._injections?.clear();
        this._injections = null;
    }

    _guard(body) {
        try { body(); }
        catch (error) {
            console.error(`Swirl window policy failed: ${error.message}`);
            this.disable();
        }
    }

    _locked() { return Main.sessionMode.isLocked || !!Main.screenShield?.locked; }

    _syncLock() {
        if (this._locked()) this._bridge?.revoke();
    }

    _match(window, boundEntry = undefined) {
        return this._bridge?.registry.match({
            native: window.get_client_type() === Meta.WindowClientType.WAYLAND,
            pid: window.get_pid(), appId: window.get_wm_class(), title: window.get_title(),
        }, boundEntry) ?? null;
    }

    _policy(window) {
        return new WindowPolicy(window, {
            dockType: Meta.WindowType.DOCK,
            time: () => global.get_current_time(),
            animating: actor => ['_mapping', '_minimizing', '_unminimizing', '_destroying']
                .some(name => Main.wm[name]?.has(actor)),
        });
    }

    _consider(window) {
        if (this._revoked.has(window)) return false;
        let state = this._owned.get(window);
        const entry = this._match(window, state?.entry);
        if (!entry || this._locked()) {
            if (state) this._hide(window);
            return false;
        }
        for (const [other, otherState] of this._owned) {
            if (other !== window && otherState.entry === entry) {
                this._animationWindows.add(window);
                this._hide(window);
                return false;
            }
        }
        if (!state) {
            state = {entry, policy: this._policy(window), signals: []};
            this._owned.set(window, state);
            this._animationWindows.add(window);
            for (const signal of ['notify::title', 'notify::wm-class', 'position-changed', 'size-changed'])
                state.signals.push(window.connect(signal, () => this._guard(() => this._consider(window))));
            state.signals.push(window.connect('unmanaged', () => this._forget(window)));
        }
        return state.policy.apply(entry.desired);
    }

    _place(entry) {
        let ready = false;
        for (const window of global.display.list_all_windows()) {
            if (this._match(window) === entry) ready = this._consider(window) || ready;
        }
        return ready;
    }

    _forget(window) {
        const state = this._owned.get(window);
        if (!state) return;
        this._owned.delete(window);
        for (const signal of state.signals) window.disconnect(signal);
    }

    _hide(window) {
        this._revoked.add(window);
        const policy = this._owned.get(window)?.policy ?? this._policy(window);
        try { policy.release(); }
        finally { this._forget(window); }
    }

    _release(entries) {
        const removed = new Set(entries);
        let failure;
        for (const [window, state] of [...this._owned]) {
            if (removed.has(state.entry)) {
                try { this._hide(window); }
                catch (error) { failure = error; }
            }
        }
        if (failure) throw failure;
    }

    _snapshot() {
        // Called before the client maps even its transparent preparation root.
        const [x, y] = global.get_pointer();
        const focused = global.display.get_focus_window();
        const manager = global.backend.get_monitor_manager();
        let monitor = null;
        for (let id = 0; id < global.display.get_n_monitors(); id++) {
            const bounds = global.display.get_monitor_geometry(id);
            if (x < bounds.x || y < bounds.y || x >= bounds.x + bounds.width || y >= bounds.y + bounds.height)
                continue;
            const connectors = manager.get_monitors()
                .map(item => item.get_connector())
                .filter(name => manager.get_monitor_for_connector(name) === id).sort();
            if (!connectors.length) throw new PolicyError('Pointer monitor has no active connector');
            monitor = {id, name: connectors[0], x: bounds.x, y: bounds.y,
                width: bounds.width, height: bounds.height, scale: global.display.get_monitor_scale(id)};
            break;
        }
        if (!monitor) throw new PolicyError('Pointer is outside all active monitors');
        const workspace = focused?.get_workspace();
        return {
            cursor: {x, y}, monitor,
            activeWindow: focused && !this._owned.has(focused) && !this._revoked.has(focused) ? {
                class: focused.get_wm_class() ?? '', title: focused.get_title() ?? '',
                pid: focused.get_pid(), workspace: {id: workspace?.index() ?? 0, name: ''},
            } : null,
        };
    }
}
