// Native window policy with Shell operations injected for deterministic tests.
export class WindowPolicy {
    constructor(window, hooks) {
        this._window = window;
        this._hooks = hooks;
        this._applying = false;
        this._focused = false;
        this.revoked = false;
    }

    apply(rect) {
        if (this.revoked || this._applying) return false;
        this._applying = true;
        try {
            const window = this._window;
            const actor = window.get_compositor_private();
            // Keep the native root transparent until committed placement is exact.
            // The client also maps a transparent preparation buffer.
            if (actor) actor.opacity = 0;
            if (window.get_window_type() !== this._hooks.dockType)
                window.set_type(this._hooks.dockType);
            window.hide_from_window_list();
            if (!sameRect(window.get_frame_rect(), rect))
                window.move_resize_frame(false, rect.x, rect.y, rect.width, rect.height);
            if (!actor?.is_mapped() || this._hooks.animating(actor)) return false;
            if (!window.is_on_all_workspaces()) window.stick();
            if (!window.is_above()) window.make_above();
            if (!sameRect(window.get_frame_rect(), rect)) return false;
            // Preserve Mutter's native actor parenting: moving a toplevel into
            // Shell's popup group can leave it painted but without Wayland
            // pointer delivery. Shell panels and system UI remain above Swirl.
            if (rect.keyboard) {
                window.raise();
                if (!this._focused) {
                    window.focus(this._hooks.time());
                    this._focused = true;
                }
            }
            actor.opacity = 255;
            // Mutter 50 updates a surface's input region without invalidating
            // the existing Clutter pick layout. The client repeats Place after
            // its first visible frame is presented, so this refresh observes
            // the committed full input region instead of the empty bootstrap.
            actor.queue_relayout();
            return true;
        } finally {
            this._applying = false;
        }
    }

    release() {
        if (this.revoked) return;
        this.revoked = true;
        try { this._window.inhibit_mapped(); }
        finally {
            const actor = this._window.get_compositor_private();
            if (actor) {
                actor.remove_all_transitions();
                actor.opacity = 0;
                actor.hide();
            }
        }
    }
}

export function sameRect(a, b) {
    return a.x === b.x && a.y === b.y && a.width === b.width && a.height === b.height;
}
