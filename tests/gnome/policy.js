import {Registry, SESSION_TTL_MS} from '../../gnome/extension/policy.js';
import {WindowPolicy} from '../../gnome/extension/window-policy.js';

let passed = 0;
function test(name, body) {
    try { body(); passed++; print(`ok ${passed} - ${name}`); }
    catch (error) { throw new Error(`${name}: ${error.message}`); }
}
function equal(actual, expected) {
    if (JSON.stringify(actual) !== JSON.stringify(expected))
        throw new Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
}
function rejects(body) {
    let rejected = false;
    try { body(); } catch { rejected = true; }
    equal(rejected, true);
}
const token = '11111111-1111-4111-8111-111111111111';
const surface = '22222222-2222-4222-8222-222222222222';
const owner = {sender: ':1.4', pid: 4242};
const geometry = {x: -1280, y: 0, width: 1280, height: 720, keyboard: false};
const candidate = {pid: 4242, native: true, appId: 'ing.ovenl.swirl.gnome',
    title: `swirl:${token}:${surface}`};
function prepared(now) {
    const registry = new Registry(now);
    registry.register(owner, token);
    registry.place(owner, token, surface, geometry);
    return registry;
}

test('real sender, PID, native app ID and full title must all match', () => {
    const registry = prepared();
    rejects(() => registry.register({sender: ':1.5', pid: 4242}, token));
    rejects(() => registry.ping({sender: ':1.4', pid: 4243}, token));
    rejects(() => registry.release({sender: ':1.5', pid: 4242}, token, surface));
    equal(registry.match(candidate)?.desired, geometry);
    for (const changed of [{pid: 4243}, {native: false}, {appId: 'swirl'},
        {title: `${candidate.title}:extra`}, {title: candidate.title.toUpperCase()},
        {title: `swirl:${token}:33333333-3333-4333-8333-333333333333`}])
        equal(registry.match({...candidate, ...changed}), null);
});
test('invalid geometry and identifiers leave the previous placement unchanged', () => {
    const registry = prepared();
    for (const bad of [{x: 1000001}, {y: -1000001}, {width: 0}, {height: 65536},
        {width: 1.5}, {x: NaN}, {keyboard: 1}])
        rejects(() => registry.place(owner, token, surface, {...geometry, ...bad}));
    rejects(() => registry.register(owner, 'not-a-uuid'));
    rejects(() => registry.place(owner, token, 'not-a-uuid', geometry));
    equal(registry.match(candidate)?.desired, geometry);
});
test('bounded sessions and surfaces permit existing updates at capacity', () => {
    const registry = prepared();
    for (let i = 2; i <= 16; i++)
        registry.register(owner, `${String(i).padStart(8, '0')}-1111-4111-8111-111111111111`);
    rejects(() => registry.register(owner, '99999999-1111-4111-8111-111111111111'));
    for (let i = 1; i < 64; i++)
        registry.place(owner, token, `${String(i).padStart(8, '0')}-2222-4222-8222-222222222222`, geometry);
    rejects(() => registry.place(owner, token, '99999999-2222-4222-8222-222222222222', geometry));
    registry.place(owner, token, surface, {...geometry, keyboard: true});
    equal(registry.match(candidate)?.desired.keyboard, true);
});
test('owner loss and explicit release revoke credentials before window cleanup', () => {
    const registry = prepared();
    equal(registry.release(owner, token, surface).length, 1);
    equal(registry.match(candidate), null);
    registry.place(owner, token, surface, geometry);
    equal(registry.dropSender(owner.sender).length, 1);
    equal(registry.match(candidate), null);
    rejects(() => registry.ping(owner, token));
});
test('a native window cannot transfer its capability by changing titles or re-registering', () => {
    const registry = prepared();
    const entry = registry.match(candidate);
    const other = '33333333-3333-4333-8333-333333333333';
    registry.place(owner, token, other, geometry);
    equal(registry.match({...candidate, title: `swirl:${token}:${other}`}, entry), null);
    registry.release(owner, token, surface);
    registry.place(owner, token, surface, geometry);
    equal(registry.match(candidate, entry), null);
});
test('heartbeats renew a lease; stalled owners cannot revive an expired lease', () => {
    let now = 0;
    const registry = prepared(() => now);
    now = SESSION_TTL_MS - 1;
    equal(registry.ping(owner, token), true);
    now += SESSION_TTL_MS - 1;
    equal(registry.expire().length, 0);
    now++;
    equal(registry.match(candidate), null);
    rejects(() => registry.ping(owner, token));
    equal(registry.expire().length, 1);
    equal(registry.expire().length, 0);
});
test('locking revokes surfaces while retaining the authenticated session for unlock', () => {
    const registry = prepared();
    const original = registry.match(candidate);
    equal(registry.clearSurfaces().length, 1);
    equal(registry.match(candidate), null);
    equal(registry.ping(owner, token), true);
    equal(registry.takeInterruption(owner, token), true);
    equal(registry.takeInterruption(owner, token), false);
    equal(registry.release(owner, token, surface), []);
    registry.place(owner, token, surface, geometry);
    equal(registry.match(candidate)?.desired, geometry);
    equal(registry.match(candidate, original), null);
});

function windowFixture() {
    const counts = {focus: 0, raise: 0, inhibit: 0, resize: 0, relayout: 0};
    const originalGroup = {};
    const actor = {
        parent: originalGroup, mapped: false, opacity: 255, hidden: false,
        get_parent() { return this.parent; },
        is_mapped() { return this.mapped; },
        queue_relayout() { counts.relayout++; },
        remove_all_transitions() {}, hide() { this.hidden = true; },
    };
    const window = {
        type: 'NORMAL', above: false, sticky: false,
        frame: {x: 0, y: 32, width: 100, height: 100},
        get_compositor_private: () => actor,
        get_window_type() { return this.type; },
        set_type(type) { this.type = type; },
        hide_from_window_list() {},
        get_frame_rect() { return this.frame; },
        move_resize_frame() { counts.resize++; },
        is_on_all_workspaces() { return this.sticky; },
        stick() { this.sticky = true; },
        is_above() { return this.above; },
        make_above() { this.above = true; },
        raise() { counts.raise++; },
        focus(time) { equal(time, 12345); counts.focus++; },
        inhibit_mapped() { counts.inhibit++; },
    };
    const hooks = {dockType: 'DOCK', time: () => 12345, animating: () => false};
    return {window, actor, counts, hooks, originalGroup, policy: new WindowPolicy(window, hooks)};
}
test('unmapped, wrong-sized and animating windows remain transparent and unfocused', () => {
    const state = windowFixture();
    const rect = {...geometry, keyboard: true};
    equal(state.policy.apply(rect), false);
    equal(state.window.type, 'DOCK');
    equal(state.actor.opacity, 0);
    state.actor.mapped = true;
    equal(state.policy.apply(rect), false);
    state.window.frame = rect;
    state.hooks.animating = () => true;
    equal(state.policy.apply(rect), false);
    equal(state.counts.focus, 0);
    equal(state.counts.relayout, 0);
    state.hooks.animating = () => false;
    equal(state.policy.apply(rect), true);
    equal(state.actor.opacity, 255);
    equal(state.actor.parent === state.originalGroup, true);
    equal(state.counts.relayout, 1);
    equal(state.counts.focus, 1);
    equal(state.policy.apply(rect), true);
    equal(state.counts.focus, 1);
    equal(state.counts.relayout, 2);
    equal(state.actor.parent === state.originalGroup, true);
});
test('passive blockers never request focus or become constrained normal windows', () => {
    const state = windowFixture();
    state.actor.mapped = true;
    state.window.frame = geometry;
    equal(state.policy.apply(geometry), true);
    equal(state.window.type, 'DOCK');
    equal(state.counts.focus, 0);
    equal(state.counts.raise, 0);
});
test('revocation hides and inhibits once, preserves native parenting, and permanently rejects placement', () => {
    const state = windowFixture();
    state.actor.mapped = true;
    state.window.frame = geometry;
    state.policy.apply(geometry);
    state.policy.release();
    state.policy.release();
    equal(state.counts.inhibit, 1);
    equal(state.actor.opacity, 0);
    equal(state.actor.hidden, true);
    equal(state.actor.parent === state.originalGroup, true);
    equal(state.policy.apply(geometry), false);
});
print(`${passed} policy tests passed`);
