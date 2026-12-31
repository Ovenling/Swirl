// The launcher always provides a fresh private bus, never the desktop bus.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import {Bridge, BUS_NAME, OBJECT_PATH, INTERFACE} from '../../gnome/extension/bridge.js';

const loop = new GLib.MainLoop(null, false);
const connections = [];
function connect() {
    const connection = Gio.DBusConnection.new_for_address_sync(
        GLib.getenv('DBUS_SESSION_BUS_ADDRESS'),
        Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
        null, null);
    connections.push(connection);
    return connection;
}
function call(connection, method, type, args, output = '()') {
    return new Promise((resolve, reject) => connection.call(BUS_NAME, OBJECT_PATH, INTERFACE,
        method, new GLib.Variant(type, args), new GLib.VariantType(output),
        Gio.DBusCallFlags.NONE, 2000, null, (source, result) => {
            try { resolve(source.call_finish(result).deep_unpack()); }
            catch (error) { reject(error); }
        }));
}
function equal(actual, expected) {
    if (JSON.stringify(actual) !== JSON.stringify(expected))
        throw new Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
}
async function rejects(promise, name = null) {
    try { await promise; } catch (error) {
        if (name) equal(Gio.DBusError.get_remote_error(error), name);
        return;
    }
    throw new Error('Unauthorized or invalid request succeeded');
}
function pause(ms) {
    return new Promise(resolve => GLib.timeout_add(GLib.PRIORITY_DEFAULT, ms, () => {
        resolve(); return GLib.SOURCE_REMOVE;
    }));
}
async function run() {
    const server = connect();
    const owner = connect();
    const stranger = connect();
    let removed = 0;
    let locked = false;
    let snapshots = 0;
    const expectedPid = new Gio.Credentials().get_unix_pid();
    const bridge = new Bridge(server, {
        locked: () => locked,
        snapshot: () => { snapshots++; return {cursor: {x: 1, y: 2}}; },
        place: entry => entry.pid === expectedPid && entry.sender === owner.get_unique_name(),
        release: entries => { removed += entries.length; },
        failed: error => { throw error; },
    });
    await bridge.start();
    try {
        const token = '11111111-1111-4111-8111-111111111111';
        const surface = '22222222-2222-4222-8222-222222222222';
        const placement = [token, surface, -1280, 0, 1280, 720, false];
        equal(await call(owner, 'Register', '(s)', [token], '(u)'), [1]);
        equal(await call(owner, 'Ping', '(s)', [token], '(b)'), [false]);
        await rejects(call(stranger, 'Register', '(s)', [token], '(u)'));
        await rejects(call(stranger, 'Ping', '(s)', [token], '(b)'));
        await rejects(call(stranger, 'Snapshot', '(s)', [token], '(s)'));
        equal(snapshots, 0);
        equal(JSON.parse((await call(owner, 'Snapshot', '(s)', [token], '(s)'))[0]), {cursor: {x: 1, y: 2}});
        await rejects(call(stranger, 'Place', '(ssiiuub)', placement, '(b)'));
        equal(await call(owner, 'Place', '(ssiiuub)', placement, '(b)'), [true]);
        await rejects(call(owner, 'Place', '(ssiiuub)', [token, surface, 0, 0, 0, 10, false], '(b)'));
        await rejects(call(stranger, 'Release', '(ss)', [token, surface]));
        await rejects(call(stranger, 'Unregister', '(s)', [token]));
        equal(removed, 0);
        await call(owner, 'Release', '(ss)', [token, surface]);
        equal(removed, 1);
        await call(owner, 'Place', '(ssiiuub)', placement, '(b)');
        locked = true;
        bridge.revoke();
        equal(removed, 2);
        equal(await call(owner, 'Ping', '(s)', [token], '(b)'), [true]);
        equal(await call(owner, 'Register', '(s)', [token], '(u)'), [1]);
        await rejects(call(owner, 'Snapshot', '(s)', [token], '(s)'), `${INTERFACE}.Locked`);
        await rejects(call(owner, 'Place', '(ssiiuub)', placement, '(b)'), `${INTERFACE}.Locked`);
        // Dropping already-revoked native roots is harmless while locked.
        await call(owner, 'Release', '(ss)', [token, surface]);
        equal(removed, 2);
        // A normal lock may last longer than a lease: authenticated heartbeats
        // keep the idle registration alive throughout it.
        for (let i = 0; i < 7; i++) {
            await pause(500);
            equal(await call(owner, 'Ping', '(s)', [token], '(b)'), [true]);
        }
        locked = false;
        equal(await call(owner, 'Ping', '(s)', [token], '(b)'), [false]);
        await call(owner, 'Place', '(ssiiuub)', placement, '(b)');
        locked = true;
        bridge.revoke();
        locked = false;
        equal(removed, 3);
        // No heartbeat observed the locked state, but withdrawal is still
        // delivered once before this same session is reusable.
        await rejects(call(owner, 'Place', '(ssiiuub)', placement, '(b)'), `${INTERFACE}.Locked`);
        equal(await call(owner, 'Ping', '(s)', [token], '(b)'), [true]);
        equal(await call(owner, 'Ping', '(s)', [token], '(b)'), [false]);
        // A lock/unlock crossing an asynchronous credential lookup must revoke
        // that in-flight invocation, even though the desktop is unlocked again.
        const realPid = bridge._pid;
        let resumePid;
        bridge._pid = () => new Promise(resolve => { resumePid = resolve; });
        const interruptedPlacement = call(owner, 'Place', '(ssiiuub)', placement, '(b)');
        for (let i = 0; i < 20 && !resumePid; i++) await pause(10);
        if (!resumePid) throw new Error('Pending authentication did not start');
        locked = true;
        bridge.revoke();
        locked = false;
        resumePid(expectedPid);
        await rejects(interruptedPlacement, `${INTERFACE}.Locked`);
        equal(snapshots, 1);
        bridge._pid = realPid;
        equal(await call(owner, 'Ping', '(s)', [token], '(b)'), [false]);
        equal(bridge.registry.match({native: true, pid: expectedPid,
            appId: 'ing.ovenl.swirl.gnome', title: `swirl:${token}:${surface}`}), null);
        await call(owner, 'Place', '(ssiiuub)', placement, '(b)');
        owner.close_sync(null);
        for (let i = 0; i < 20 && removed !== 4; i++) await pause(10);
        equal(removed, 4);
        await call(stranger, 'Register', '(s)', [token], '(u)');
        await call(stranger, 'Place', '(ssiiuub)', placement, '(b)');
        await pause(3350);
        equal(removed, 5);
        await rejects(call(stranger, 'Ping', '(s)', [token], '(b)'));
        await call(stranger, 'Register', '(s)', [token], '(u)');
        await call(stranger, 'Place', '(ssiiuub)', placement, '(b)');
        bridge.stop();
        equal(removed, 6);
        await rejects(call(stranger, 'Ping', '(s)', [token], '(b)'));
        print('Private D-Bus tests passed: sender/PID authentication, snapshot, lock, disconnect, expiry, disable');
    } finally { bridge.stop(); }
}
let failure;
run().catch(error => { failure = error; }).finally(() => loop.quit());
loop.run();
for (const connection of connections) {
    if (!connection.is_closed()) connection.close_sync(null);
}
if (failure) throw failure;
