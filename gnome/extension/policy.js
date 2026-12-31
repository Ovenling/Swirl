// Authorization is independent of Shell so it can be tested on a private bus.
export const APP_ID = 'ing.ovenl.swirl.gnome';
export const SESSION_TTL_MS = 3000;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const TITLE = /^swirl:([0-9a-f-]{36}):([0-9a-f-]{36})$/;

export class PolicyError extends Error {}
export class LockedError extends PolicyError {}

function requireUuid(value) {
    if (typeof value !== 'string' || !UUID.test(value))
        throw new PolicyError('Expected a canonical lowercase UUID');
}

function requireGeometry(rect) {
    for (const axis of ['x', 'y']) {
        if (!Number.isInteger(rect[axis]) || Math.abs(rect[axis]) > 1000000)
            throw new PolicyError('Coordinates must be integers within +/-1000000');
    }
    for (const dimension of ['width', 'height']) {
        if (!Number.isInteger(rect[dimension]) || rect[dimension] < 1 || rect[dimension] > 65535)
            throw new PolicyError('Dimensions must be integers within 1..65535');
    }
    if (typeof rect.keyboard !== 'boolean')
        throw new PolicyError('Keyboard capability must be a boolean');
}

export class Registry {
    constructor(now = () => Date.now()) {
        this._sessions = new Map();
        this._now = now;
    }

    register(principal, token) {
        requireUuid(token);
        if (!principal.sender?.startsWith(':') || !Number.isInteger(principal.pid) || principal.pid <= 0)
            throw new PolicyError('An authenticated unique bus owner and PID are required');
        if (this._sessions.has(token)) {
            this._session(principal, token);
            return 1;
        }
        if (this._sessions.size >= 16)
            throw new PolicyError('Session limit reached');
        this._sessions.set(token, {...principal, lastSeen: this._now(), interrupted: false, surfaces: new Map()});
        return 1;
    }

    _session(principal, token) {
        requireUuid(token);
        const session = this._sessions.get(token);
        if (!session || session.sender !== principal.sender || session.pid !== principal.pid ||
            this._now() - session.lastSeen >= SESSION_TTL_MS)
            throw new PolicyError('Session expired or does not belong to this caller');
        session.lastSeen = this._now();
        return session;
    }

    ping(principal, token) {
        this._session(principal, token);
        return true;
    }

    takeInterruption(principal, token) {
        const session = this._session(principal, token);
        const interrupted = session.interrupted;
        session.interrupted = false;
        return interrupted;
    }

    requireAvailable(principal, token) {
        const session = this._session(principal, token);
        if (session.interrupted)
            throw new LockedError('A lock withdrew this session\'s surfaces; acknowledge it with Ping');
        return session;
    }

    place(principal, token, surface, desired) {
        const session = this.requireAvailable(principal, token);
        requireUuid(surface);
        requireGeometry(desired);
        let entry = session.surfaces.get(surface);
        if (!entry) {
            if (session.surfaces.size >= 64)
                throw new PolicyError('Surface limit reached');
            entry = {token, surface, pid: session.pid, sender: session.sender, desired: null};
            session.surfaces.set(surface, entry);
        }
        entry.desired = {...desired};
        return entry;
    }

    match(window, boundEntry = undefined) {
        if (!window.native || window.appId !== APP_ID)
            return null;
        const parts = TITLE.exec(window.title ?? '');
        if (!parts) return null;
        const session = this._sessions.get(parts[1]);
        if (!session || session.pid !== window.pid || this._now() - session.lastSeen >= SESSION_TTL_MS)
            return null;
        const entry = session.surfaces.get(parts[2]) ?? null;
        // A title change must never transfer an already-owned native window's
        // capability to another registration, including a reused surface UUID.
        return boundEntry !== undefined && boundEntry !== entry ? null : entry;
    }

    release(principal, token, surface) {
        const session = this._session(principal, token);
        requireUuid(surface);
        const entry = session.surfaces.get(surface);
        session.surfaces.delete(surface);
        return entry ? [entry] : [];
    }

    unregister(principal, token) {
        const session = this._session(principal, token);
        this._sessions.delete(token);
        return [...session.surfaces.values()];
    }

    _dropWhere(predicate) {
        const removed = [];
        for (const [token, session] of this._sessions) {
            if (predicate(session)) {
                this._sessions.delete(token);
                removed.push(...session.surfaces.values());
            }
        }
        return removed;
    }

    dropSender(sender) {
        return this._dropWhere(session => session.sender === sender);
    }

    expire() {
        const now = this._now();
        return this._dropWhere(session => now - session.lastSeen >= SESSION_TTL_MS);
    }

    clearSurfaces() {
        const removed = [];
        for (const session of this._sessions.values()) {
            session.interrupted ||= session.surfaces.size > 0;
            removed.push(...session.surfaces.values());
            session.surfaces.clear();
        }
        return removed;
    }

    clear() {
        return this._dropWhere(() => true);
    }
}
