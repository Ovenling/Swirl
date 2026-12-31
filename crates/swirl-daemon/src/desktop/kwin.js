// Temporary read-only KWin 6 context query. No focus, geometry or cursor changes.
function swirlContext() {
    var window = workspace.activeWindow;
    if (!window || !window.managed || window.deleted) return null;
    var desktop = workspace.currentDesktop;
    return {
        class: String(window.resourceClass || ""),
        title: String(window.caption || ""),
        pid: Number(window.pid || 0),
        workspace: {
            id: desktop ? Number(desktop.x11DesktopNumber || 0) : 0,
            name: desktop ? String(desktop.name || "") : ""
        }
    };
}
