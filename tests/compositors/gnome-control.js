// Test-only control of an owned headless GNOME Shell, explicitly in test mode.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

if (GLib.getenv('SWIRL_PRIVATE_COMPOSITOR_TEST') !== '1' ||
    !GLib.getenv('DBUS_SESSION_BUS_ADDRESS')?.startsWith('unix:path=/tmp/swirl-native-comp-'))
    throw new Error('An explicitly owned Swirl test bus is required');

const [action, value] = ARGV;
if (action === 'eval') {
    const [ok, result] = Gio.DBus.session.call_sync('org.gnome.Shell', '/org/gnome/Shell',
        'org.gnome.Shell', 'Eval', new GLib.Variant('(s)', [value]),
        new GLib.VariantType('(bs)'), Gio.DBusCallFlags.NONE, 5000, null).deep_unpack();
    if (!ok) throw new Error(result);
    print(result || 'null');
} else if (action === 'screenshot') {
    const [ok, filename] = Gio.DBus.session.call_sync('org.gnome.Shell.Screenshot',
        '/org/gnome/Shell/Screenshot', 'org.gnome.Shell.Screenshot', 'Screenshot',
        new GLib.Variant('(bbs)', [false, false, value]), new GLib.VariantType('(bs)'),
        Gio.DBusCallFlags.NONE, 5000, null).deep_unpack();
    if (!ok) throw new Error('Private Shell screenshot failed');
    print(JSON.stringify(filename));
} else {
    throw new Error(`Unknown test action ${action}`);
}
